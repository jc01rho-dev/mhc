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
    cell::Cell,
    collections::HashMap,
    ffi::OsString,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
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

/// One task directory's records, shared by every reader in the process (senpi#8168): each session used
/// to list and parse every record on its own 4 s poll, so a host holding many restored sessions over a
/// busy directory parsed thousands of files a second while every session was idle. A record is parsed
/// again only when its size or mtime changed, and inside one [`with_shared_listing`] batch (the process
/// poll) a directory is listed once for every session that reads it.
#[derive(Default)]
struct TaskDirectory {
    records: HashMap<OsString, CachedRecord>,
    counts: HashMap<String, u64>,
    listed_in_batch: Option<u64>,
}

impl TaskDirectory {
    fn refresh(&mut self, directory: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(directory) else {
            self.records.clear();
            self.counts.clear();
            return false;
        };
        let files: Vec<(OsString, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|entry| (entry.file_name(), entry.path()))
            .filter(|(_, path)| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        self.records
            .retain(|name, _| files.iter().any(|(file, _)| file == name));
        let mut counts: HashMap<String, u64> = HashMap::new();
        for (name, path) in files {
            let Ok(metadata) = std::fs::metadata(&path) else {
                self.records.remove(&name);
                continue;
            };
            // A FIFO or device behind a `*.json` name would block `read` forever, with the directory table locked.
            if !metadata.is_file() {
                self.records.remove(&name);
                continue;
            }
            let modified = metadata.modified().ok();
            let size = metadata.len();
            let unchanged = self
                .records
                .get(&name)
                .is_some_and(|cached| cached.modified == modified && cached.size == size);
            if !unchanged {
                // Task records are an external, concurrently-written boundary: an unreadable record is
                // not cached, so the next refresh retries it.
                let parsed = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                let Some(record) = parsed else {
                    self.records.remove(&name);
                    continue;
                };
                self.records.insert(
                    name.clone(),
                    CachedRecord {
                        modified,
                        size,
                        owners: active_owners(&record),
                    },
                );
            }
            if let Some(cached) = self.records.get(&name) {
                for owner in &cached.owners {
                    *counts.entry(owner.clone()).or_default() += 1;
                }
            }
        }
        self.counts = counts;
        true
    }
}

fn task_directories() -> &'static Mutex<HashMap<PathBuf, TaskDirectory>> {
    static DIRECTORIES: OnceLock<Mutex<HashMap<PathBuf, TaskDirectory>>> = OnceLock::new();
    DIRECTORIES.get_or_init(Default::default)
}

thread_local! {
    /// The shared-listing batch this thread reads in; unset means every read lists the directory.
    static CURRENT_BATCH: Cell<Option<u64>> = const { Cell::new(None) };
}

fn next_batch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct BatchRestore(Option<u64>);
impl Drop for BatchRestore {
    fn drop(&mut self) {
        CURRENT_BATCH.with(|cell| cell.set(self.0));
    }
}

/// Runs `poll` as one shared-listing batch: every task directory it reads is listed at most once
/// however many sessions read it (senpi#8168).
pub fn with_shared_listing(poll: impl FnOnce()) {
    let outer = CURRENT_BATCH.with(|cell| cell.replace(Some(next_batch())));
    let _restore = BatchRestore(outer);
    poll();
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
    count_running_child_tasks_in_batch(cwd, session, CURRENT_BATCH.with(Cell::get))
}

/// Counts this session's pending or running child tasks; inside one shared batch the directory is
/// listed at most once for every session that reads it (senpi#8168).
pub fn count_running_child_tasks_in_batch(cwd: &Path, session: &str, batch: Option<u64>) -> u64 {
    let directory = cwd.join(".omo/senpi-task/tasks");
    let mut directories = task_directories()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listed = {
        let state = directories.entry(directory.clone()).or_default();
        if batch.is_none() || state.listed_in_batch != batch {
            let listed = state.refresh(&directory);
            if listed {
                state.listed_in_batch = batch;
            }
            listed
        } else {
            true
        }
    };
    if !listed {
        directories.remove(&directory);
        return 0;
    }
    directories
        .get(&directory)
        .and_then(|state| state.counts.get(session))
        .copied()
        .unwrap_or(0)
}

/// One unref'd interval per period for every session of the process, not one per session (senpi#8168).
pub type SharedPollTick =
    Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

struct SharedPoll {
    /// Distinguishes this poll from a later one with the same key: a stopped loop must not read
    /// the ticks of its replacement.
    generation: u64,
    ticks: Vec<(u64, SharedPollTick)>,
    next_tick: u64,
    stop: Arc<tokio::sync::Notify>,
    _task: JoinHandle<()>,
}

type SharedPollKey = (tokio::runtime::Id, u64);

fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn shared_polls() -> &'static Mutex<HashMap<SharedPollKey, SharedPoll>> {
    static POLLS: OnceLock<Mutex<HashMap<SharedPollKey, SharedPoll>>> = OnceLock::new();
    POLLS.get_or_init(Default::default)
}

/// A tick registered on a process-wide poll; leaving it removes the tick, and the timer ends with the
/// last one. A poll belongs to the tokio runtime that started it: one process runs one runtime, and a
/// test binary that builds several keeps each runtime's timer to itself.
pub struct SharedPollRegistration {
    key: SharedPollKey,
    id: u64,
    in_flight: Arc<tokio::sync::Mutex<()>>,
    active: Arc<AtomicBool>,
    registered: AtomicBool,
}

impl SharedPollRegistration {
    /// Leaves the shared poll, awaiting a tick already running so teardown can wait for its report.
    pub async fn unregister(&self) {
        self.deactivate();
        let _finished = self.in_flight.lock().await;
    }
    /// Stops this registration from starting a tick and removes it from the process-wide poll. The
    /// last registration stops the poll's loop without aborting a tick already in flight.
    fn deactivate(&self) {
        if !self.registered.swap(false, Ordering::AcqRel) {
            return;
        }
        self.active.store(false, Ordering::Release);
        let mut polls = shared_polls()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = {
            let Some(poll) = polls.get_mut(&self.key) else {
                return;
            };
            poll.ticks.retain(|(id, _)| *id != self.id);
            poll.ticks.is_empty()
        };
        if empty && let Some(poll) = polls.remove(&self.key) {
            poll.stop.notify_one();
        }
    }
}
impl Drop for SharedPollRegistration {
    fn drop(&mut self) {
        self.deactivate();
    }
}

pub fn schedule_shared_poll(
    period: std::time::Duration,
    tick: SharedPollTick,
) -> SharedPollRegistration {
    let period_ms = u64::try_from(period.as_millis()).unwrap_or(u64::MAX);
    let key = (tokio::runtime::Handle::current().id(), period_ms);
    let in_flight = Arc::new(tokio::sync::Mutex::new(()));
    let active = Arc::new(AtomicBool::new(true));
    let gate = in_flight.clone();
    let tick_active = active.clone();
    let tick: SharedPollTick = Arc::new(move |batch| {
        let future = tick(batch);
        let gate = gate.clone();
        let tick_active = tick_active.clone();
        Box::pin(async move {
            let _running = gate.lock().await;
            // A tick queued before unregister must not start after unregister returned.
            if !tick_active.load(Ordering::Acquire) {
                return;
            }
            future.await;
        })
    });
    let mut polls = shared_polls()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(poll) = polls.get_mut(&key) {
        poll.next_tick += 1;
        let id = poll.next_tick;
        poll.ticks.push((id, tick));
        return SharedPollRegistration {
            key,
            id,
            in_flight,
            active,
            registered: AtomicBool::new(true),
        };
    }
    // Anchor the interval at creation time rather than at the spawned task's first poll.
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    // A late wake (a stopped process, a slow report) re-runs once, not once per missed tick.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let generation = next_generation();
    let stop = Arc::new(tokio::sync::Notify::new());
    let task = tokio::spawn(run_shared_poll(key, generation, interval, stop.clone()));
    polls.insert(
        key,
        SharedPoll {
            generation,
            ticks: vec![(1, tick)],
            next_tick: 1,
            stop,
            _task: task,
        },
    );
    SharedPollRegistration {
        key,
        id: 1,
        in_flight,
        active,
        registered: AtomicBool::new(true),
    }
}

async fn run_shared_poll(
    key: SharedPollKey,
    generation: u64,
    mut interval: tokio::time::Interval,
    stop: Arc<tokio::sync::Notify>,
) {
    loop {
        tokio::select! {
            biased;
            _ = stop.notified() => break,
            _ = interval.tick() => {}
        }
        let ticks = {
            let mut polls = shared_polls()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(poll) = polls.get_mut(&key) else {
                break;
            };
            if poll.generation != generation || poll.ticks.is_empty() {
                break;
            }
            poll.ticks
                .iter()
                .map(|(_, tick)| tick.clone())
                .collect::<Vec<_>>()
        };
        let batch = next_batch();
        let mut pending = tokio::task::JoinSet::new();
        for tick in ticks {
            pending.spawn(tick(batch));
        }
        while pending.join_next().await.is_some() {}
    }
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
    poll: Option<SharedPollRegistration>,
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
                if let Some(previous)=guard.poll.take(){previous.deactivate();}
                let poll_state=state.clone();let poll_ctx=ctx.clone();
                let tick: SharedPollTick=Arc::new(move|batch|{
                    let poll_state=poll_state.clone();let poll_ctx=poll_ctx.clone();
                    Box::pin(async move{
                        if poll_state.lock().expect("reporter lock").stopped{return;}
                        let cwd=poll_ctx.cwd.clone();let session=poll_ctx.session_manager.session_id().to_owned();
                        let Ok(count)=tokio::task::spawn_blocking(move||count_running_child_tasks_in_batch(&cwd,&session,Some(batch))).await else{return};
                        {let mut guard=poll_state.lock().expect("reporter lock");if guard.stopped{return;}guard.state.child_count=count;}
                        publish(poll_state.clone()).await;
                    })
                });
                guard.poll=Some(schedule_shared_poll(std::time::Duration::from_secs(4),tick));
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
                                poll.unregister().await;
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

#[cfg(test)]
mod shared_poll_tests {
    use super::*;

    fn recording_tick(seen: Arc<Mutex<Vec<u64>>>) -> SharedPollTick {
        Arc::new(move |batch| {
            let seen = seen.clone();
            Box::pin(async move {
                seen.lock().expect("ticks").push(batch);
            })
        })
    }

    /// The shared poll table is process-global; each test checks only its own runtime's entries.
    fn polls_here() -> Vec<(u64, usize)> {
        let runtime = tokio::runtime::Handle::current().id();
        shared_polls()
            .lock()
            .expect("polls")
            .iter()
            .filter(|(key, _)| key.0 == runtime)
            .map(|(key, poll)| (key.1, poll.ticks.len()))
            .collect()
    }

    async fn wait_for_ticks(seen: &Arc<Mutex<Vec<u64>>>, expected: usize) {
        for _ in 0..10_000 {
            if seen.lock().expect("ticks").len() >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!(
            "expected {expected} ticks, saw {}",
            seen.lock().expect("ticks").len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_timer_per_period_serves_every_session_and_ends_with_the_last() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let first = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(seen.clone()),
        );
        let second = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(seen.clone()),
        );
        {
            let polls = polls_here();
            assert_eq!(polls.len(), 1, "one process timer for every session");
            assert_eq!(polls[0].1, 2);
        }
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        wait_for_ticks(&seen, 2).await;
        let batches = seen.lock().expect("ticks").clone();
        assert_eq!(batches[0], batches[1], "both ticks ran in one shared batch");
        first.unregister().await;
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        wait_for_ticks(&seen, 3).await;
        assert_eq!(
            seen.lock().expect("ticks").len(),
            3,
            "the remaining session still polls"
        );
        second.unregister().await;
        assert!(
            polls_here().is_empty(),
            "the timer ends with the last session"
        );
        tokio::time::advance(std::time::Duration::from_secs(8)).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            seen.lock().expect("ticks").len(),
            3,
            "nothing polls after the last session left"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_registration_removes_it_and_stops_the_last_poll() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let first = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(seen.clone()),
        );
        let second = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(seen.clone()),
        );
        drop(first);
        {
            let polls = polls_here();
            assert_eq!(polls.len(), 1);
            assert_eq!(polls[0].1, 1);
        }
        drop(second);
        assert!(
            polls_here().is_empty(),
            "dropping the last registration ends its poll"
        );
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(seen.lock().expect("ticks").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn unregister_waits_for_an_in_flight_tick_and_does_not_abort_it() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tick: SharedPollTick = {
            let started = started.clone();
            let release = release.clone();
            let completed = completed.clone();
            Arc::new(move |_| {
                let started = started.clone();
                let release = release.clone();
                let completed = completed.clone();
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    completed.store(true, Ordering::SeqCst);
                })
            })
        };
        let registration = schedule_shared_poll(std::time::Duration::from_secs(4), tick);
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
            .await
            .expect("the tick started");
        let unregister = tokio::spawn(async move {
            registration.unregister().await;
        });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !completed.load(Ordering::SeqCst),
            "unregister waits for the running tick"
        );
        assert!(!unregister.is_finished());
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), unregister)
            .await
            .expect("unregister finishes after the tick")
            .expect("unregister task");
        assert!(
            completed.load(Ordering::SeqCst),
            "the running tick completed instead of being aborted"
        );
        assert!(polls_here().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_old_registration_does_not_remove_a_new_poll() {
        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let old = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(first_seen.clone()),
        );
        old.unregister().await;
        let second_seen = Arc::new(Mutex::new(Vec::new()));
        let new = schedule_shared_poll(
            std::time::Duration::from_secs(4),
            recording_tick(second_seen.clone()),
        );
        drop(old);
        {
            let polls = polls_here();
            assert_eq!(polls.len(), 1);
            assert_eq!(polls[0].1, 1);
        }
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
        wait_for_ticks(&second_seen, 1).await;
        assert!(first_seen.lock().expect("ticks").is_empty());
        new.unregister().await;
    }

    #[test]
    fn a_panicking_poll_restores_the_outer_batch() {
        let before = CURRENT_BATCH.with(|cell| cell.get());
        let result = std::panic::catch_unwind(|| with_shared_listing(|| panic!("boom")));
        assert!(result.is_err());
        assert_eq!(CURRENT_BATCH.with(|cell| cell.get()), before);
    }

    #[test]
    fn a_missing_task_directory_is_not_kept_in_the_shared_table() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("gone");
        let directory = cwd.join(".omo/senpi-task/tasks");
        assert_eq!(count_running_child_tasks(&cwd, "s"), 0);
        assert!(
            !task_directories()
                .lock()
                .expect("directories")
                .contains_key(&directory)
        );
        task_directories().lock().expect("directories").insert(
            directory.clone(),
            TaskDirectory {
                listed_in_batch: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(count_running_child_tasks_in_batch(&cwd, "s", Some(1)), 0);
        assert!(
            !task_directories()
                .lock()
                .expect("directories")
                .contains_key(&directory),
            "a batch refresh of a missing directory removes the stale entry"
        );
    }
}
