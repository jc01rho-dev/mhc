use crate::{
    client::{HerdrClient, HerdrMethod},
    state::{
        HerdrReport, HerdrState, HerdrStateEvent, herdr_blocked_kind, is_herdr_blocked_event,
        reduce_herdr_state, select_herdr_blocked_kind, select_herdr_report,
    },
};
use maho_ext_api::{
    BusSubscription, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionMode, ExtensionUi, NotificationType, ProgramStatus,
    ProgramStatusState, SessionManager, SessionReason,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::task::JoinHandle;

pub type HerdrEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub type HerdrClock = Arc<dyn Fn() -> u64 + Send + Sync>;
pub type HerdrDebug = Arc<dyn Fn(&str) + Send + Sync>;

/// Herdr drops a reported resume command whenever its process probe names another agent in the pane. That
/// happens when herdr cannot read this process's `HERDR_AGENT` hint and finds a provider's `claude` child by
/// name. An unchanged re-report is a no-op for herdr and restores a dropped command.
const RESUME_REASSERT: std::time::Duration = std::time::Duration::from_secs(30);
/// A user reporter is a text file; reading stops at this many bytes.
const REPORTER_READ_LIMIT: u64 = 1024 * 1024;
/// What a `herdr-*` extension that reports the pane itself contains; one that reports from another file says
/// the second.
const REPORTER_SIGNS: [&[u8]; 2] = [b"pane.report_agent", b"HERDR_REPORTER="];

#[derive(Clone)]
pub struct HerdrDependencies {
    pub env: HerdrEnv,
    pub now: HerdrClock,
    pub debug: HerdrDebug,
}
impl Default for HerdrDependencies {
    fn default() -> Self {
        Self {
            env: Arc::new(|name| std::env::var(name).ok()),
            now: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| {
                        elapsed.as_millis().try_into().unwrap_or(u64::MAX)
                    })
            }),
            debug: Arc::new(|_message| {}),
        }
    }
}

/// The loaded extension that reports this pane itself. The name alone says nothing: any herdr tool may carry
/// it (omo#18274). A file nobody can read counts as one, since two reporters on one pane would overwrite each
/// other.
pub fn user_reporter(paths: &[String], debug: &HerdrDebug) -> Option<String> {
    paths
        .iter()
        .find(|path| {
            let path = path.as_str();
            let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
            if !name.starts_with("herdr-")
                || ![".ts", ".js", ".mjs"].iter().any(|ext| name.ends_with(ext))
            {
                return false;
            }
            let source = match read_source(path) {
                Ok(source) => source,
                Err(_) => {
                    debug(&format!(
                        "Herdr reporter unreadable; treating it as one: {path}"
                    ));
                    return true;
                }
            };
            if source[..source.len().min(400)]
                .windows(b"HERDR_INTEGRATION_ID=".len())
                .any(|window| window == b"HERDR_INTEGRATION_ID=")
            {
                return false;
            }
            REPORTER_SIGNS
                .iter()
                .any(|sign| source.windows(sign.len()).any(|window| window == *sign))
        })
        .cloned()
}
fn read_source(path: &str) -> std::io::Result<Vec<u8>> {
    let mut source = Vec::new();
    std::fs::File::open(path)?
        .take(REPORTER_READ_LIMIT)
        .read_to_end(&mut source)?;
    Ok(source)
}
struct CachedRecord {
    modified: Option<std::time::SystemTime>,
    size: u64,
    owners: Vec<String>,
}

type TaskDirectoryCache = HashMap<PathBuf, HashMap<OsString, CachedRecord>>;

/// One task directory's records, shared by every reader in the process (senpi#8168): a record is parsed
/// again only when its size or mtime changed, so a poll over an idle directory parses nothing.
fn task_directories() -> &'static Mutex<TaskDirectoryCache> {
    static DIRECTORIES: OnceLock<Mutex<TaskDirectoryCache>> = OnceLock::new();
    DIRECTORIES.get_or_init(Default::default)
}

fn active_owners(record: &Value) -> Vec<String> {
    if !matches!(
        record.get("status").and_then(Value::as_str),
        Some("running" | "pending")
    ) {
        return Vec::new();
    }
    let mut owners: Vec<String> = Vec::new();
    for key in ["root_session_id", "parent_session_id"] {
        if let Some(owner) = record.get(key).and_then(Value::as_str)
            && !owners.iter().any(|known| known == owner)
        {
            owners.push(owner.to_owned());
        }
    }
    owners
}

pub fn count_running_child_tasks(cwd: &Path, session: &str) -> u64 {
    let directory = cwd.join(".omo/senpi-task/tasks");
    let mut directories = task_directories()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Ok(entries) = std::fs::read_dir(&directory) else {
        directories.remove(&directory);
        return 0;
    };
    let files: Vec<(OsString, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| (entry.file_name(), entry.path()))
        .filter(|(_, path)| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    let records = directories.entry(directory).or_default();
    records.retain(|name, _| files.iter().any(|(file, _)| file == name));
    let mut count: u64 = 0;
    for (name, path) in files {
        let Ok(metadata) = std::fs::metadata(&path) else {
            records.remove(&name);
            continue;
        };
        // A FIFO or device behind a `*.json` name would block `read` forever, with the directory table locked.
        if !metadata.is_file() {
            records.remove(&name);
            continue;
        }
        let modified = metadata.modified().ok();
        let size = metadata.len();
        let unchanged = records
            .get(&name)
            .is_some_and(|cached| cached.modified == modified && cached.size == size);
        if !unchanged {
            // Task records are an external, concurrently-written boundary: an unreadable record is not
            // cached, so the next poll retries it.
            let parsed = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let Some(record) = parsed else {
                records.remove(&name);
                continue;
            };
            records.insert(
                name.clone(),
                CachedRecord {
                    modified,
                    size,
                    owners: active_owners(&record),
                },
            );
        }
        if records
            .get(&name)
            .is_some_and(|cached| cached.owners.iter().any(|owner| owner == session))
        {
            count += 1;
        }
    }
    count
}
struct ReporterState {
    deps: HerdrDependencies,
    client: Option<Arc<HerdrClient>>,
    bound: Option<Arc<dyn SessionManager>>,
    ui: Option<Arc<dyn ExtensionUi>>,
    last_program_status: Option<ProgramStatus>,
    state: HerdrState,
    stopped: bool,
    last_report: Option<String>,
    title: Option<String>,
    subscriptions: Vec<BusSubscription>,
    poll: Option<JoinHandle<()>>,
    resume_timer: Option<JoinHandle<()>>,
    pending: Vec<JoinHandle<()>>,
}
impl ReporterState {
    fn owns(&self, ctx: &ExtensionContext) -> bool {
        !self.stopped
            && self
                .bound
                .as_ref()
                .is_some_and(|bound| Arc::ptr_eq(bound, &ctx.session_manager))
    }
    fn session_ref(&self) -> serde_json::Map<String, Value> {
        let Some(bound) = &self.bound else {
            return Default::default();
        };
        match bound.session_file() {
            Some(path) => json!({"agent_session_path":path.to_string_lossy()})
                .as_object()
                .expect("object")
                .clone(),
            None => json!({"agent_session_id":bound.session_id()})
                .as_object()
                .expect("object")
                .clone(),
        }
    }
}
type Delivery = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;
fn enqueue(
    state: &mut ReporterState,
    method: HerdrMethod,
    params: serde_json::Map<String, Value>,
) -> Option<Delivery> {
    let work = state.client.as_ref()?.send(method, params);
    let debug = state.deps.debug.clone();
    Some(Box::pin(async move {
        let result = work.await;
        if let Err(error) = &result {
            debug(&error.to_string());
        }
        result
    }))
}
fn report_program_status(state: &mut ReporterState, report: &HerdrReport) {
    let program_state = match report.state.as_str() {
        "blocked" => ProgramStatusState::Blocked,
        "working" => ProgramStatusState::Working,
        _ => ProgramStatusState::Idle,
    };
    let status = ProgramStatus {
        state: program_state,
        kind: select_herdr_blocked_kind(&state.state),
        message: report.message.clone(),
    };
    if state.last_program_status.as_ref() == Some(&status) {
        return;
    }
    if let Some(ui) = &state.ui {
        ui.set_program_status(Some(status.clone()));
    }
    state.last_program_status = Some(status);
}
fn publish_begin(state: &mut ReporterState) -> Option<(Delivery, String)> {
    if state.stopped || state.bound.is_none() {
        return None;
    }
    let report = select_herdr_report(&state.state);
    report_program_status(state, &report);
    let key = serde_json::to_string(&report).expect("report serializes");
    if state.last_report.as_ref() == Some(&key) {
        return None;
    }
    state.last_report = Some(key.clone());
    let mut params = state.session_ref();
    params.insert("agent".into(), "pi".into());
    params.insert("state".into(), report.state.into());
    if let Some(message) = report.message {
        params.insert("message".into(), message.into());
    }
    enqueue(state, HerdrMethod::ReportAgent, params).map(|work| (work, key))
}
async fn publish_finish(state: Arc<Mutex<ReporterState>>, work: Delivery, key: String) {
    if work.await.is_err() {
        let mut guard = state.lock().expect("reporter lock");
        if guard.last_report.as_ref() == Some(&key) {
            guard.last_report = None;
        }
    }
}
async fn publish(state: Arc<Mutex<ReporterState>>) {
    let work = {
        let mut guard = state.lock().expect("reporter lock");
        publish_begin(&mut guard)
    };
    if let Some((work, key)) = work {
        publish_finish(state, work, key).await;
    }
}
/// `reportResume`: the pane's resume command. Only the first report is a session start; a re-report omits
/// `session_start_source` so it does not read as a new session to herdr.
fn report_resume(
    state: &Arc<Mutex<ReporterState>>,
    session_start_source: Option<String>,
) -> Option<Delivery> {
    let mut guard = state.lock().expect("reporter lock");
    if guard.stopped || guard.bound.is_none() {
        return None;
    }
    let mut params = guard.session_ref();
    params.insert("agent".into(), "pi".into());
    let resume_target = guard
        .bound
        .as_ref()
        .map(|bound| {
            bound.session_file().map_or_else(
                || bound.session_id().to_owned(),
                |path| path.to_string_lossy().into_owned(),
            )
        })
        .unwrap_or_default();
    params.insert(
        "resume_argv".into(),
        json!([maho_core::config::app_command(), "--session", resume_target]),
    );
    if let Some(source) = session_start_source {
        params.insert("session_start_source".into(), source.into());
    }
    enqueue(&mut guard, HerdrMethod::ReportAgentSession, params)
}
async fn report_title(state: Arc<Mutex<ReporterState>>, ctx: &ExtensionContext) {
    let title = ctx.session_manager.get_session_name().unwrap_or_default();
    let work = {
        let mut guard = state.lock().expect("reporter lock");
        if guard.title.as_ref() == Some(&title) {
            return;
        }
        guard.title = Some(title.clone());
        enqueue(
            &mut guard,
            HerdrMethod::ReportMetadata,
            json!({"title":title,"display_agent":maho_core::config::app_command()})
                .as_object()
                .expect("object")
                .clone(),
        )
    };
    if let Some(work) = work
        && work.await.is_err()
    {
        let mut guard = state.lock().expect("reporter lock");
        if guard.title.as_ref() == Some(&title) {
            guard.title = None;
        }
    }
}
pub struct Herdr;
impl Extension for Herdr {
    fn register(&self, api: &mut ExtensionApi) {
        HerdrExtension::default().register(api);
    }
}

#[derive(Clone, Default)]
pub struct HerdrExtension {
    pub deps: HerdrDependencies,
}
impl Extension for HerdrExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let deps = self.deps.clone();
        let state = Arc::new(Mutex::new(ReporterState {
            deps: deps.clone(),
            client: None,
            bound: None,
            ui: None,
            last_program_status: None,
            state: HerdrState::default(),
            stopped: false,
            last_report: None,
            title: None,
            subscriptions: Vec::new(),
            poll: None,
            resume_timer: None,
            pending: Vec::new(),
        }));
        let start = state.clone();
        let bus = api.events.clone();
        let start_deps = deps.clone();
        api.on(EventKind::SessionStart,Arc::new(move|event,ctx|{
            let state=start.clone();let bus=bus.clone();let deps=start_deps.clone();Box::pin(async move{
                let ExtensionEvent::SessionStart(event)=event else{return Ok(EventResult::None)};
                // The name alone says nothing: any herdr tool may carry it (omo#18274), so the loaded file's text decides.
                // Read and reported outside the reporter lock: the read is disk I/O and the notice an outside UI callback.
                let socket=match ((deps.env)("HERDR_ENV"),(deps.env)("HERDR_SOCKET_PATH"),(deps.env)("HERDR_PANE_ID")){
                    (Some(enabled),Some(socket),Some(pane)) if enabled=="1"&&!socket.is_empty()&&!pane.is_empty()=>Some((socket,pane)),
                    _=>None,
                };
                let reporter=socket.as_ref().filter(|_|ctx.mode==ExtensionMode::Tui).and_then(|_|user_reporter(&ctx.loaded_extension_paths,&deps.debug));
                {
                    let mut guard=state.lock().expect("reporter lock");if guard.stopped||guard.bound.is_some()||ctx.mode!=ExtensionMode::Tui{return Ok(EventResult::None);}
                    // Program status (OSC 7501) reaches any terminal that reads it, such as herdr panes that set no
                    // HERDR_* variables (senpi#5321); only the herdr socket client keeps those preconditions.
                    guard.bound=Some(ctx.session_manager.clone());guard.ui=Some(ctx.ui.clone());
                    if let Some((socket,pane))=socket
                        &&reporter.is_none(){
                        guard.client=Some(Arc::new(HerdrClient::new(socket,pane,deps.now.clone())));
                    }
                    guard.state.turn_active = !ctx.is_idle();guard.state.child_count=count_running_child_tasks(&ctx.cwd,ctx.session_manager.session_id());
                    for channel in ["herdr:blocked","terminal_monitor_state"]{
                        let callback=state.clone();
                        guard.subscriptions.push(bus.on(channel,Arc::new(move|value|{
                            let mut guard=callback.lock().expect("reporter lock");if guard.stopped{return;}
                            let event=if channel=="herdr:blocked"{
                                if !is_herdr_blocked_event(value){return;}
                                HerdrStateEvent::Blocked{active:value["active"].as_bool().expect("validated"),id:value["id"].as_str().expect("validated").into(),label:value.get("label").and_then(Value::as_str).map(str::to_owned),kind:herdr_blocked_kind(value)}
                            }else{
                                if !maho_ext_builtin_loose::monitor_state_event::is_terminal_monitor_state_event(value){return;}
                                let count=value["activeCount"].as_u64().or_else(||value["activeCount"].as_f64().and_then(|count|count.to_string().parse().ok())).expect("validated integer count");HerdrStateEvent::Monitors{count}
                            };
                            guard.state=reduce_herdr_state(guard.state.clone(),event);
                            guard.pending.retain(|handle|!handle.is_finished());
                            if let Some((work,key))=publish_begin(&mut guard){
                                let state=callback.clone();
                                guard.pending.push(tokio::spawn(publish_finish(state,work,key)));
                            }
                        })));
                    }
                }
                if let Some(reporter)=reporter {
                    (deps.debug)(&format!("Herdr builtin deferred to a loaded user reporter: {reporter}"));
                    ctx.ui.notify(&format!("This pane's herdr status comes from {reporter}, not from {}.",maho_core::config::app_command()),NotificationType::Info);
                }
                report_title(state.clone(),ctx).await;
                publish(state.clone()).await;
                // Herdr accepts a resume command only after this reporter holds the pane.
                if let Some(work)=report_resume(&state,Some(format!("{:?}",event.reason).to_lowercase())){let _result=work.await;}
                let mut guard=state.lock().expect("reporter lock");
                if !guard.stopped && guard.client.is_some() {
                    // A herdr restart reopens the pane from the last reported resume command, which herdr drops when its
                    // process probe names another agent in the pane; an unchanged re-report is a no-op and restores it.
                    let mut interval=tokio::time::interval_at(tokio::time::Instant::now()+RESUME_REASSERT,RESUME_REASSERT);
                    // A late wake (a stopped process, a slow report) re-reports once, not once per missed tick.
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    let resume_state=state.clone();
                    guard.resume_timer=Some(tokio::spawn(async move{
                        loop{
                            interval.tick().await;
                            if resume_state.lock().expect("reporter lock").stopped{break;}
                            if let Some(work)=report_resume(&resume_state,None){let _result=work.await;}
                        }
                    }));
                }
                let poll_state=state.clone();let poll_ctx=ctx.clone();guard.poll=Some(tokio::spawn(async move{
                    let mut interval=tokio::time::interval_at(tokio::time::Instant::now()+std::time::Duration::from_secs(4),std::time::Duration::from_secs(4));
                    loop{
                        interval.tick().await;
                        if poll_state.lock().expect("reporter lock").stopped{break;}
                        let cwd=poll_ctx.cwd.clone();let session=poll_ctx.session_manager.session_id().to_owned();
                        let Ok(count)=tokio::task::spawn_blocking(move||count_running_child_tasks(&cwd,&session)).await else{break};
                        {let mut guard=poll_state.lock().expect("reporter lock");if guard.stopped{break;}guard.state.child_count=count;}
                        publish(poll_state.clone()).await;
                    }
                }));
                Ok(EventResult::None)
            })
        }));
        for kind in [
            EventKind::SessionInfoChanged,
            EventKind::AgentStart,
            EventKind::AgentSettled,
            EventKind::SessionShutdown,
        ] {
            let state = state.clone();
            api.on(
                kind,
                Arc::new(move |event, ctx| {
                    let state = state.clone();
                    Box::pin(async move {
                        if !state.lock().expect("reporter lock").owns(ctx) {
                            return Ok(EventResult::None);
                        }
                        if kind == EventKind::SessionInfoChanged {
                            report_title(state, ctx).await;
                            return Ok(EventResult::None);
                        }
                        if let ExtensionEvent::SessionShutdown(event) = event {
                            let (pending, poll, resume_timer) = {
                                let mut guard = state.lock().expect("reporter lock");
                                if guard.stopped {
                                    return Ok(EventResult::None);
                                }
                                guard.stopped = true;
                                let poll = guard.poll.take();
                                if let Some(poll) = &poll {
                                    poll.abort();
                                }
                                let resume_timer = guard.resume_timer.take();
                                if let Some(resume_timer) = &resume_timer {
                                    resume_timer.abort();
                                }
                                guard.subscriptions.clear();
                                (std::mem::take(&mut guard.pending), poll, resume_timer)
                            };
                            if event.reason == SessionReason::Quit {
                                ctx.ui.set_program_status(None);
                            }
                            if let Some(poll) = poll {
                                let _result = poll.await;
                            }
                            if let Some(resume_timer) = resume_timer {
                                let _result = resume_timer.await;
                            }
                            for work in pending {
                                let _result = work.await;
                            }
                            let drain = state
                                .lock()
                                .expect("reporter lock")
                                .client
                                .as_ref()
                                .map(|client| client.drain());
                            if let Some(drain) = drain {
                                drain.await;
                            }
                            if event.reason == SessionReason::Quit {
                                let work = enqueue(
                                    &mut state.lock().expect("reporter lock"),
                                    HerdrMethod::ReleaseAgent,
                                    json!({"agent":"pi"}).as_object().expect("object").clone(),
                                );
                                if let Some(work) = work {
                                    let _result = work.await;
                                }
                            }
                        } else {
                            let count = if kind == EventKind::AgentSettled {
                                let cwd = ctx.cwd.clone();
                                let session = ctx.session_manager.session_id().to_owned();
                                tokio::task::spawn_blocking(move || {
                                    count_running_child_tasks(&cwd, &session)
                                })
                                .await
                                .ok()
                            } else {
                                None
                            };
                            {
                                let mut guard = state.lock().expect("reporter lock");
                                guard.state.turn_active =
                                    kind == EventKind::AgentStart || !ctx.is_idle();
                                if let Some(count) = count {
                                    guard.state.child_count = count;
                                }
                            }
                            publish(state).await;
                        }
                        Ok(EventResult::None)
                    })
                }),
            );
        }
    }
}
