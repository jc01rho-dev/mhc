//! The task manager: starts children in the foreground or background under a concurrency limit,
//! persists their state, waits for and retrieves results, cancels, and resumes a finished task in
//! its own session. Design ported from the oh-my-pi task model (executor + async job delivery +
//! `parallel.ts` semaphore + `restore.ts` follow-up turns), adapted to process children.
use crate::agents::AgentDefinition;
use crate::child_model_scope::{ChildModelScopeUnknownError, child_model_scope};
use crate::credentials::{
    CredentialFailure, annotate, classify, describe_exhausted_chain, refusal_detail, refusal_of,
    split_model, tail_chars,
};
use crate::ids::{IdAllocator, name_from_task};
use crate::isolation::{TaskObserver, WorkspaceIsolation};
use crate::models::{FallbackPlan, ModelChoice, resolve_without_allowed};
use crate::record::{
    MODEL_CHAIN_EXHAUSTED, ModelRefusal, PendingMessage, RefusalReason, StateDir, TaskRecord,
    TaskStatus, is_task_child, now_ms, reconcile,
};
use crate::runner::{CancelToken, ChildPermissions, RunOutcome, RunSpec, TaskRunner};
use crate::settings::TaskSettings;
use crate::steering::{ACT_ON_RECEIVED, Admission, Transcript, read_transcript};
use crate::summary::format_result;
use maho_config::allowed_providers::{allowed_providers_refusal, is_provider_allowed};
use maho_lsp::hooks::{HookChain, Mutation};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Follow-up message of a resume that names none.
pub const DEFAULT_RESUME_PROMPT: &str =
    "Continue the task where you stopped and finish it. Reply with the final result.";

/// Called with the record and its `<task-result>` envelope when a background run settles.
pub type SettledCallback = Arc<dyn Fn(&TaskRecord, &str) + Send + Sync>;

/// Resolves once the delivery that reports a settled run has been handed over.
pub type SettledAck = tokio::sync::oneshot::Receiver<()>;

/// Like [`SettledCallback`], but hands back the [`SettledAck`] the settle waits for before waking
/// its waiters, so a transport can batch results without blocking a runtime thread.
pub type SettledAckCallback = Arc<dyn Fn(&TaskRecord, &str) -> SettledAck + Send + Sync>;

/// Reads a session's current permission mode and tool exclusions for the children it starts.
pub type PermissionSource = Arc<dyn Fn() -> ChildPermissions + Send + Sync>;

/// Reads the `task.allowedProviders` a session holds its launches to (`None` = every provider).
pub type AllowedProvidersSource = Arc<dyn Fn() -> Option<Vec<String>> + Send + Sync>;

/// Reads the `provider/id` models with usable credentials of a session that starts tasks. Under a
/// `task.allowedProviders` list it is read at each launch, resume and run, so it must report the
/// credentials as they are then (a login made since the session started included).
pub type AvailableModelsSource = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub struct TaskManagerOptions {
    pub state: StateDir,
    pub settings: TaskSettings,
    pub runner: Arc<dyn TaskRunner>,
    pub isolation: Option<Arc<dyn WorkspaceIsolation>>,
    pub observers: Vec<Arc<dyn TaskObserver>>,
    /// Post-run hooks over the files a child changed (e.g. LSP diagnostics).
    pub hooks: HookChain,
    /// Depth of the process that owns this manager.
    pub depth: u32,
}

/// A new task.
#[derive(Clone, Debug)]
pub struct SpawnRequest {
    pub agent: AgentDefinition,
    pub task: String,
    /// Shared background prepended to the task.
    pub context: Option<String>,
    pub name: Option<String>,
    pub choice: ModelChoice,
    pub cwd: PathBuf,
    pub background: bool,
    pub isolated: bool,
    /// Team (or other grouping) recorded on the task.
    pub group: Option<String>,
    /// Pane preference recorded on the task (`None` = observer default).
    pub pane: Option<bool>,
    /// Skip the background-delivery callback for this task.
    pub quiet: bool,
    /// Session that spawns the task (recorded for ownership checks).
    pub owner_session: Option<String>,
    /// Root session of the spawning session.
    pub root_session: Option<String>,
}

struct Live {
    cancel: CancelToken,
    done: tokio::sync::watch::Receiver<bool>,
    /// Distinguishes launches of the same id (a settled run must not remove its successor).
    generation: u64,
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A steering delivery written into a running child's inbox, kept until the run settles.
#[derive(Clone, Debug)]
pub(crate) struct WrittenSteer {
    pub path: PathBuf,
    pub message: PendingMessage,
}

pub struct TaskManager {
    options: TaskManagerOptions,
    ids: Mutex<IdAllocator>,
    live: Mutex<HashMap<String, Live>>,
    /// Serializes record writes so the pending list is never lost to a concurrent save.
    io: Mutex<()>,
    /// Tasks with a `task_send` or cancel in progress.
    busy: Mutex<std::collections::HashSet<String>>,
    /// Live tasks being cancelled, with the reason to record.
    cancelling: Mutex<HashMap<String, Option<String>>>,
    /// Steering deliveries written per task during its current run.
    steers: Mutex<HashMap<String, Vec<WrittenSteer>>>,
    steer: Mutex<Option<Arc<dyn crate::control::SteerChannel>>>,
    slots: Option<Arc<tokio::sync::Semaphore>>,
    on_settled: Mutex<Option<SettledCallback>>,
    on_settled_ack: Mutex<Option<SettledAckCallback>>,
    /// Tool calls waiting to return a task's result themselves (`task_output` with `wait`), by the
    /// launch generation they wait on: a resumed run of the same id gets its own slot.
    readers: Mutex<HashMap<u64, ReaderSlot>>,
    /// The permission mode of each session that starts tasks here, by session id; a run takes
    /// its owner's mode when it starts.
    permissions: Mutex<HashMap<String, PermissionSource>>,
    /// The `task.allowedProviders` each session that starts tasks here reads now, by session id; a
    /// launch, resume and run are held to what its owner reads then.
    allowed_providers: Mutex<HashMap<String, AllowedProvidersSource>>,
    /// Where each session that starts tasks here reads its available models, by session id; a
    /// child under `task.allowedProviders` is scoped to the listed ones (omo #16712).
    available_models: Mutex<HashMap<String, AvailableModelsSource>>,
}

/// Waiting `task_output` calls of one task, and the settled background result handed to them
/// instead of a message.
#[derive(Default)]
struct ReaderSlot {
    /// Waiting readers; the entry goes away once the last one leaves.
    count: usize,
    /// A settled background result whose message delivery was skipped because readers wait on it.
    /// The reader that returns it takes it here; a reader that ends without returning it (the wait
    /// timed out or was cancelled) hands it back to delivery.
    handoff: Option<TaskRecord>,
    /// The settle path decided about delivery for the current settle: it either handed the result
    /// over or delivered it. A reader that loads the settled record after that returns it without
    /// claiming the decision.
    decided: bool,
    /// A reader returned the settled result before the settle path decided about delivery: the
    /// settle path then skips the message.
    returned: bool,
    /// The launch left `live`: no reader joins this generation any more. Until then a decided slot
    /// stays, so that a later reader of the same launch cannot start an undecided one.
    finished: bool,
}

/// One registered reader of a task's result; dropping it (also when the waiting call is
/// cancelled) unregisters it and delivers a result it did not return.
struct Reader {
    manager: Arc<TaskManager>,
    /// The launch generation this reader waits on.
    generation: u64,
    /// This reader took the settled result handed over for it.
    taken: bool,
}

impl Reader {
    /// Registers a reader of the live launch of `id` and returns it with that launch's done
    /// signal; `None` when `id` is not live (there is no settle left to wait for).
    fn new(
        manager: &Arc<TaskManager>,
        id: &str,
    ) -> Option<(Self, tokio::sync::watch::Receiver<bool>)> {
        // Registered under the live lock: the launch marks its slot finished only after it left
        // `live`, so it sees every reader of its generation.
        let live = lock(&manager.live);
        let entry = live.get(id)?;
        lock(&manager.readers)
            .entry(entry.generation)
            .or_default()
            .count += 1;
        let reader = Self {
            manager: Arc::clone(manager),
            generation: entry.generation,
            taken: false,
        };
        Some((reader, entry.done.clone()))
    }

    /// Settles, in one step, how this reader returns the settled result: it takes the result the
    /// settle path handed over, or, when the settle path has not decided about delivery yet,
    /// records that it returns the result so that the settle path skips the message. Returns the
    /// handed-over result.
    fn claim(&mut self) -> Option<TaskRecord> {
        let mut readers = lock(&self.manager.readers);
        let slot = readers.get_mut(&self.generation)?;
        if let Some(record) = slot.handoff.take() {
            self.taken = true;
            return Some(record);
        }
        if !slot.decided {
            slot.returned = true;
            self.taken = true;
        }
        None
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let deliver = {
            let mut readers = lock(&self.manager.readers);
            let Some(slot) = readers.get_mut(&self.generation) else {
                return;
            };
            slot.count -= 1;
            if slot.count > 0 {
                return;
            }
            if slot.returned {
                // The settle path still has to see that a reader returned the result; it removes
                // the entry.
                return;
            }
            let handoff = if self.taken {
                None
            } else {
                slot.handoff.take()
            };
            // A decided slot of a launch still in `live` stays for the launch to remove.
            if !slot.decided || slot.finished {
                readers.remove(&self.generation);
            }
            handoff
        };
        if let Some(record) = deliver {
            let manager = Arc::clone(&self.manager);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    manager.deliver(&record).await;
                });
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Waits until a launch's done signal is set or `timeout` passes (`None` = no limit).
async fn wait_for_done(
    mut receiver: tokio::sync::watch::Receiver<bool>,
    timeout: Option<Duration>,
) {
    let settled = receiver.wait_for(|done| *done);
    match timeout {
        Some(limit) => {
            let _ = tokio::time::timeout(limit, settled).await;
        }
        None => {
            let _ = settled.await;
        }
    }
}

/// The child's user message: the shared context (when any) and the task.
pub fn compose_prompt(context: Option<&str>, task: &str) -> String {
    match context.map(str::trim).filter(|c| !c.is_empty()) {
        Some(context) => format!("# Context\n{context}\n\n# Task\n{}", task.trim()),
        None => task.trim().to_owned(),
    }
}

async fn git_status(cwd: &Path) -> Option<BTreeSet<String>> {
    let mut command = tokio::process::Command::new("git");
    maho_support::clear_repository_env(command.as_std_mut());
    let output = command
        .args(["status", "--porcelain", "--untracked-files=all"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    })
}

fn changed_files(before: &BTreeSet<String>, after: &BTreeSet<String>) -> Vec<String> {
    after
        .difference(before)
        .filter_map(|line| line.get(3..))
        .map(|path| match path.split_once(" -> ") {
            Some((_, renamed)) => renamed.to_owned(),
            None => path.to_owned(),
        })
        .collect()
}

impl TaskManager {
    pub fn new(options: TaskManagerOptions) -> Arc<Self> {
        let slots = (options.settings.concurrency > 0)
            .then(|| Arc::new(tokio::sync::Semaphore::new(options.settings.concurrency)));
        let ids = IdAllocator::seeded_from(&options.state.root);
        Arc::new(Self {
            options,
            ids: Mutex::new(ids),
            live: Mutex::default(),
            io: Mutex::default(),
            busy: Mutex::default(),
            cancelling: Mutex::default(),
            steers: Mutex::default(),
            steer: Mutex::default(),
            slots,
            on_settled: Mutex::default(),
            on_settled_ack: Mutex::default(),
            readers: Mutex::default(),
            permissions: Mutex::default(),
            allowed_providers: Mutex::default(),
            available_models: Mutex::default(),
        })
    }

    /// Sets where `session`'s permission mode is read for the tasks it owns.
    pub fn set_permission_source(&self, session: &str, source: PermissionSource) {
        lock(&self.permissions).insert(session.to_owned(), source);
    }

    /// The permission mode a run of a task owned by `owner` inherits.
    fn child_permissions(&self, owner: Option<&str>) -> ChildPermissions {
        let source = owner.and_then(|owner| lock(&self.permissions).get(owner).cloned());
        source.map(|read| read()).unwrap_or_default()
    }

    /// Sets where `session` reads the `task.allowedProviders` its launches are held to.
    pub fn set_allowed_providers_source(&self, session: &str, source: AllowedProvidersSource) {
        lock(&self.allowed_providers).insert(session.to_owned(), source);
    }

    /// Sets where `session`'s available models are read when a task it owns is launched, resumed
    /// or run, to scope the child under `task.allowedProviders` (omo #16712).
    pub fn set_available_models_source(&self, session: &str, source: AvailableModelsSource) {
        lock(&self.available_models).insert(session.to_owned(), source);
    }

    /// `task.allowedProviders` at launch (omo #16403): a child whose `model` is unlisted, names no
    /// provider or is unset cannot be proven to stay on the list, so it is refused. The list is the
    /// one the `owner` session reads now, else the one this manager started with. A list that
    /// matches none of the owner's available models is refused too (omo #16712): the child's scope
    /// would be empty, which means every model. So is an owner that has no source of available
    /// models, which is no fault of the list.
    fn refuse_unlisted_model(
        &self,
        owner: Option<&str>,
        model: Option<&str>,
    ) -> Result<(), String> {
        let Some(allowed) = self.allowed_providers_for(owner) else {
            return Ok(());
        };
        let model = model.unwrap_or_default();
        if !is_provider_allowed(model, Some(allowed.as_slice())) {
            return Err(allowed_providers_refusal(model, &allowed));
        }
        self.scope_under(owner, &allowed).map(|_| ())
    }

    /// Computes the child's model scope and re-checks `model` under the same live
    /// `task.allowedProviders` snapshot when a queued or resumed run starts (omo #16403, #16712).
    /// Checks the scope first so a reload that leaves no available models under the list reports
    /// `ChildModelScopeEmptyError` / `ChildModelScopeUnknownError`, then refuses a model that the
    /// narrowed list no longer permits. Without a list the child keeps its own scope.
    fn child_scope_for_run(
        &self,
        owner: Option<&str>,
        model: Option<&str>,
    ) -> Result<Option<Vec<String>>, String> {
        let Some(allowed) = self.allowed_providers_for(owner) else {
            return Ok(None);
        };
        let scoped = self.scope_under(owner, &allowed)?;
        let model = model.unwrap_or_default();
        if !is_provider_allowed(model, Some(allowed.as_slice())) {
            return Err(allowed_providers_refusal(model, &allowed));
        }
        Ok(scoped)
    }

    /// The `task.allowedProviders` the `owner` session reads now, else the one this manager started
    /// with (`None` = every provider).
    fn allowed_providers_for(&self, owner: Option<&str>) -> Option<Vec<String>> {
        let source = owner.and_then(|owner| lock(&self.allowed_providers).get(owner).cloned());
        match source {
            Some(read) => read(),
            None => self.options.settings.allowed_providers.clone(),
        }
    }

    /// The `owner` session's available models, read now; `None` when no source reports them for it.
    fn available_models_for(&self, owner: Option<&str>) -> Option<Vec<String>> {
        let source = owner.and_then(|owner| lock(&self.available_models).get(owner).cloned())?;
        Some(source())
    }

    /// The scope of a child of `owner` under the list `allowed`: the listed models among those
    /// `owner` can use now. Refused when the list matches none, and when `owner` has no source of
    /// available models (no scope can be computed, which is not the list's doing).
    fn scope_under(
        &self,
        owner: Option<&str>,
        allowed: &[String],
    ) -> Result<Option<Vec<String>>, String> {
        let Some(available) = self.available_models_for(owner) else {
            return Err(ChildModelScopeUnknownError {
                allowed_providers: allowed.to_vec(),
            }
            .to_string());
        };
        child_model_scope(&available, Some(allowed)).map_err(|error| error.to_string())
    }

    /// Sets the channel that steers running children (`None` = sends to a running task are
    /// queued as a follow-up run).
    pub fn set_steer_channel(&self, channel: Option<Arc<dyn crate::control::SteerChannel>>) {
        *lock(&self.steer) = channel;
    }

    pub(crate) fn steer_channel(&self) -> Option<Arc<dyn crate::control::SteerChannel>> {
        lock(&self.steer).clone()
    }

    pub(crate) fn busy(&self) -> &Mutex<std::collections::HashSet<String>> {
        &self.busy
    }

    pub(crate) fn cancelling(&self) -> &Mutex<HashMap<String, Option<String>>> {
        &self.cancelling
    }

    pub(crate) fn steers(&self) -> &Mutex<HashMap<String, Vec<WrittenSteer>>> {
        &self.steers
    }

    pub(crate) fn live_here(&self, id: &str) -> bool {
        self.is_live(id)
    }

    pub(crate) fn cancel_token(&self, id: &str) -> Option<CancelToken> {
        lock(&self.live).get(id).map(|live| live.cancel.clone())
    }

    /// Saves `record`, keeping the pending list stored on disk (the pending list is only changed
    /// through [`TaskManager::update`]).
    fn persist(&self, record: &TaskRecord) {
        let _io = lock(&self.io);
        let mut record = record.clone();
        if let Some(stored) = self.options.state.load(&record.id) {
            record.pending_messages = stored.pending_messages;
        }
        let _ = self.options.state.save(&record);
    }

    /// Loads, changes and saves the record of `id` under the record lock.
    ///
    /// # Errors
    /// Unknown id or a write error.
    pub(crate) fn update<T>(
        &self,
        id: &str,
        change: impl FnOnce(&mut TaskRecord) -> T,
    ) -> Result<(TaskRecord, T), String> {
        let _io = lock(&self.io);
        let mut record = self
            .options
            .state
            .load(id)
            .ok_or_else(|| format!("Unknown task \"{id}\""))?;
        let value = change(&mut record);
        self.options
            .state
            .save(&record)
            .map_err(|error| format!("cannot save the task record: {error}"))?;
        Ok((record, value))
    }

    pub fn state(&self) -> &StateDir {
        &self.options.state
    }

    pub fn settings(&self) -> &TaskSettings {
        &self.options.settings
    }

    /// Sets the delivery callback for background results.
    pub fn set_on_settled(&self, callback: Option<SettledCallback>) {
        *lock(&self.on_settled) = callback;
    }

    /// Sets the delivery callback whose returned ack is awaited before waiters wake.
    pub fn set_on_settled_ack(&self, callback: Option<SettledAckCallback>) {
        *lock(&self.on_settled_ack) = callback;
    }

    fn is_live(&self, id: &str) -> bool {
        lock(&self.live).contains_key(id)
    }

    /// The record of `id`, reconciled against live processes.
    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        // A task saves its final record before leaving `live`: checking before the load keeps a
        // concurrently finishing task from being overwritten as interrupted, and checking after
        // keeps the original guard for one that starts in between.
        let live_before = self.is_live(id);
        let mut record = self.options.state.load(id)?;
        if reconcile(&mut record, live_before || self.is_live(id)) {
            self.persist(&record);
        }
        Some(record)
    }

    /// Every task of this state directory, oldest first.
    pub fn list(&self) -> Vec<TaskRecord> {
        let live: std::collections::HashSet<String> = lock(&self.live).keys().cloned().collect();
        self.options
            .state
            .load_all()
            .into_iter()
            .map(|mut record| {
                let owned = live.contains(&record.id) || self.is_live(&record.id);
                if reconcile(&mut record, owned) {
                    self.persist(&record);
                }
                record
            })
            .collect()
    }

    /// The `<task-result>` envelope of `id` (current state).
    pub fn result_text(&self, id: &str) -> Option<String> {
        let record = self.get(id)?;
        Some(self.envelope(&record))
    }

    fn envelope(&self, record: &TaskRecord) -> String {
        let state = &self.options.state;
        format_result(
            record,
            &state.read_output(&record.id),
            &state.read_log_tail(&record.id, 4_000),
            &state.output_path(&record.id).to_string_lossy(),
        )
    }

    /// Starts a task; returns its record (queued or running). The run continues on the tokio
    /// runtime.
    ///
    /// # Errors
    /// Isolation requested without a backend, or the state directory cannot be written.
    pub fn start(self: &Arc<Self>, request: SpawnRequest) -> Result<TaskRecord, String> {
        self.refuse_unlisted_model(
            request.owner_session.as_deref(),
            request.choice.model.as_deref(),
        )?;
        if request.isolated && self.options.isolation.is_none() {
            return Err(
                "isolated tasks need a workspace isolation backend, which this build does not provide"
                    .to_owned(),
            );
        }
        let base = request
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| name_from_task(&request.task));
        let state = &self.options.state;
        std::fs::create_dir_all(&state.root)
            .map_err(|error| format!("cannot create {}: {error}", state.root.display()))?;
        let id = loop {
            let candidate = lock(&self.ids).allocate(&base);
            match std::fs::File::create_new(state.record_path(&candidate)) {
                Ok(_) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("cannot reserve task id {candidate}: {error}")),
            }
        };
        let mut system = request.agent.system_prompt.clone();
        if let Some(append) = request.choice.prompt_append.as_deref() {
            system.push_str("\n\n");
            system.push_str(append);
        }
        // The id is reserved by an empty record file; a failed start must not leave it behind.
        let release = |id: &str| {
            for path in [state.record_path(id), state.prompt_path(id)] {
                let _ = std::fs::remove_file(path);
            }
        };
        if !system.trim().is_empty() {
            std::fs::write(state.prompt_path(&id), system.trim()).map_err(|error| {
                release(&id);
                format!("cannot write the task prompt: {error}")
            })?;
        }
        let mut exclude = request.agent.disallowed_tools.clone();
        for tool in &request.choice.disabled_tools {
            if !exclude.contains(tool) {
                exclude.push(tool.clone());
            }
        }
        let record = TaskRecord {
            id: id.clone(),
            agent: request.agent.name.clone(),
            description: request
                .task
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect(),
            status: TaskStatus::Queued,
            model: request.choice.model.clone(),
            thinking: request.choice.thinking.clone(),
            model_source: request.choice.source.clone(),
            session_id: uuid::Uuid::new_v4().to_string(),
            cwd: request.cwd.clone(),
            background: request.background,
            pid: None,
            exit_code: None,
            error: None,
            runs: 1,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            changed_files: Vec::new(),
            hook_notes: Vec::new(),
            tools: request.agent.tools.clone(),
            exclude_tools: exclude,
            isolated: request.isolated,
            group: request.group.clone(),
            pane: request.pane,
            quiet: request.quiet,
            name: request.name.clone().filter(|name| !name.trim().is_empty()),
            owner_session: request.owner_session.clone(),
            root_session: request.root_session.clone(),
            pending_messages: Vec::new(),
            dropped_providers: Vec::new(),
            dropped_models: Vec::new(),
            model_refusals: Vec::new(),
            failure_kind: None,
            pid_started_at_ms: None,
        };
        state.save(&record).map_err(|error| {
            release(&id);
            format!("cannot save the task record: {error}")
        })?;
        let prompt = compose_prompt(request.context.as_deref(), &request.task);
        self.launch(record.clone(), prompt, request.choice.fallback.clone());
        Ok(record)
    }

    /// Runs a finished task again in its own session with a follow-up `prompt`.
    ///
    /// # Errors
    /// Unknown id, or the task is still active.
    pub fn resume(
        self: &Arc<Self>,
        id: &str,
        prompt: Option<&str>,
        background: bool,
    ) -> Result<TaskRecord, String> {
        let _io = lock(&self.io);
        let Some(mut record) = self.options.state.load(id) else {
            return Err(format!("Unknown task \"{id}\""));
        };
        reconcile(&mut record, self.is_live(id));
        if record.status.is_active() {
            return Err(format!(
                "Task \"{id}\" is still {}; wait for it or cancel it first",
                record.status.as_str()
            ));
        }
        if record.isolated && self.options.isolation.is_none() {
            return Err(format!(
                "Task \"{id}\" ran isolated and cannot be resumed here"
            ));
        }
        // A record kept from before the allowlist narrowed is held to it like a new task.
        self.refuse_unlisted_model(record.owner_session.as_deref(), record.model.as_deref())?;
        let prompt = prompt
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(DEFAULT_RESUME_PROMPT)
            .to_owned();
        // Messages left over from an earlier parent process run first, then the new prompt; steers
        // the child's transcript already holds are not sent again (task.md Delta D7).
        let transcript = self.transcript(&record);
        drop_admitted(&mut record.pending_messages, transcript.as_ref());
        let mut texts: Vec<String> = std::mem::take(&mut record.pending_messages)
            .into_iter()
            .map(|message| message.text)
            .collect();
        texts.push(prompt);
        prepare_next_run(&mut record, background);
        self.options
            .state
            .save(&record)
            .map_err(|error| format!("cannot save the task record: {error}"))?;
        self.launch(record.clone(), texts.join("\n\n"), None);
        Ok(record)
    }

    /// The child's transcript of `record`'s session (`None` = not found or unreadable).
    fn transcript(&self, record: &TaskRecord) -> Option<Transcript> {
        read_transcript(&self.options.state.sessions_dir(), &record.session_id)
    }

    /// task.md Delta D4 and omo #11355, #10832, #11343, #12182: after a failed **first** run whose
    /// text says its model was refused, moves the task to the next designated model (fresh
    /// session, same first prompt) at that model's own reasoning. A credential failure or an
    /// account-wide usage limit drops the whole provider (the parent session's model stays the last
    /// candidate of a credential failure); a model the route does not serve, a context window below
    /// the start minimum or a limit scoped to the model drops that model only and walks the
    /// designated chain alone. Returns the re-queued record and the note to keep about the failed
    /// attempt; when no designated model is left, `settled` fails as `model_chain_exhausted`.
    fn reroute(
        &self,
        settled: &mut TaskRecord,
        plan: Option<&FallbackPlan>,
    ) -> Option<(TaskRecord, String)> {
        let plan = plan?;
        if settled.status != TaskStatus::Failed
            || settled.runs != 1
            || settled.model_source.starts_with("explicit")
            || lock(&self.cancelling).contains_key(&settled.id)
            || !self
                .options
                .state
                .read_output(&settled.id)
                .trim()
                .is_empty()
        {
            return None;
        }
        let failed = settled.model.clone()?;
        let (provider, id) = split_model(&failed)?;
        let log_tail = self.options.state.read_log_tail(&settled.id, 4_000);
        let error = settled.error.as_deref().unwrap_or_default();
        let text = format!("{error}\n{log_tail}");
        let refusal = refusal_of(&text, Some(id))?;
        let entry = ModelRefusal {
            model: failed.clone(),
            reason: refusal.reason,
            detail: refusal_detail(error).or_else(|| {
                log_tail
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .and_then(refusal_detail)
            }),
        };
        let mut dropped = settled.dropped_providers.clone();
        let mut dropped_models = settled.dropped_models.clone();
        let provider_wide = refusal.drops_provider(provider, &settled.model_refusals);
        if provider_wide {
            if !dropped.iter().any(|p| p == provider) {
                dropped.push(provider.to_owned());
            }
        } else if !dropped_models.contains(&failed) {
            dropped_models.push(failed.clone());
        }
        let allowed = self.allowed_providers_for(settled.owner_session.as_deref());
        let with_parent = refusal.reason == RefusalReason::NotSignedIn;
        let Some((model, thinking)) = resolve_without_allowed(
            plan,
            &dropped,
            &dropped_models,
            with_parent,
            allowed.as_deref(),
        ) else {
            let parent_for_exhaust = plan.parent_model.as_deref().filter(|parent| {
                allowed
                    .as_deref()
                    .is_none_or(|list| is_provider_allowed(parent, Some(list)))
            });
            self.exhaust(settled, entry, &log_tail, parent_for_exhaust);
            return None;
        };
        // Steers written to the refused attempt were never acted on; their pending entries ride
        // the retry's prompt, so the inbox files go and they are not reclaimed again later.
        for steer in lock(&self.steers).remove(&settled.id).unwrap_or_default() {
            let _ = std::fs::remove_file(&steer.path);
        }
        let reason = match (refusal.reason, classify(&text, Some(id))) {
            (RefusalReason::NotSignedIn, CredentialFailure::Missing) => "signed out",
            (RefusalReason::NotSignedIn, _) => "credentials rejected",
            (other, _) => other.label(),
        };
        let failure = settled
            .error
            .as_deref()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .or(entry.detail.as_deref())
            .unwrap_or(reason);
        let note = format!("Attempt on {failed} failed ({reason}); retried on {model}: {failure}");
        let base = settled
            .model_source
            .split(" (fallback")
            .next()
            .unwrap_or_default()
            .to_owned();
        let dropped_what = if provider_wide {
            provider
        } else {
            failed.as_str()
        };
        let source = format!("{base} (fallback: {dropped_what} {reason})");
        let (record, ()) = self
            .update(&settled.id, |record| {
                record.model = Some(model.clone());
                record.thinking.clone_from(&thinking);
                record.model_source = source;
                record.dropped_providers.clone_from(&dropped);
                record.dropped_models.clone_from(&dropped_models);
                record.model_refusals.push(entry);
                // The failed session holds the refused turn: the retry starts a fresh one.
                record.session_id = uuid::Uuid::new_v4().to_string();
                record.status = TaskStatus::Queued;
                record.pid = None;
                record.pid_started_at_ms = None;
                record.exit_code = None;
                record.error = None;
                record.finished_at_ms = None;
                record.changed_files.clear();
                record.hook_notes.clear();
            })
            .ok()?;
        Some((record, note))
    }

    /// Fails `settled` as [`MODEL_CHAIN_EXHAUSTED`]: its error, which the parent reads in the
    /// task result, lists every designated model that refused it and why (omo model-refusals.ts
    /// `terminalFailureFields`).
    fn exhaust(
        &self,
        settled: &mut TaskRecord,
        last: ModelRefusal,
        log_tail: &str,
        parent_model: Option<&str>,
    ) {
        let mut refusals = settled.model_refusals.clone();
        refusals.push(last);
        let description = describe_exhausted_chain(settled, &refusals, parent_model);
        let updated = self.update(&settled.id, |record| {
            let original = record
                .error
                .as_deref()
                .map(str::trim_end)
                .filter(|error| !error.is_empty())
                .map_or_else(|| tail_chars(log_tail.trim(), 1_000), str::to_owned);
            record.error = Some(if original.is_empty() {
                description
            } else {
                format!("{original}\n{description}")
            });
            record.failure_kind = Some(MODEL_CHAIN_EXHAUSTED.to_owned());
            record.model_refusals = refusals;
        });
        if let Ok((record, ())) = updated {
            *settled = record;
        }
    }

    fn launch(self: &Arc<Self>, record: TaskRecord, prompt: String, plan: Option<FallbackPlan>) {
        let cancel = CancelToken::default();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        lock(&self.live).insert(
            record.id.clone(),
            Live {
                cancel: cancel.clone(),
                done: done_rx,
                generation,
            },
        );
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let id = record.id.clone();
            let mut next = (record, prompt);
            let mut notes = Vec::new();
            let settled = loop {
                let (mut settled, ran) = manager
                    .execute(next.0, next.1, cancel.clone(), std::mem::take(&mut notes))
                    .await;
                if let Some((record, note)) = manager.reroute(&mut settled, plan.as_ref()) {
                    // Not a new task and not a new delivery: the same first prompt again,
                    // including the messages queued before the first run.
                    notes.push(note);
                    next = (record, ran);
                    continue;
                }
                match manager.follow_up(&mut settled) {
                    Some(follow_up) => {
                        // Each settled run of a background task is reported, also when queued
                        // messages start another run right away.
                        manager.deliver(&settled).await;
                        next = follow_up;
                    }
                    None => break settled,
                }
            };
            // Keep the task live until delivery finishes so waiters still wait on done. A
            // `task_output` call waiting on this task returns the result as its tool result, so a
            // message as well would show the parent the same result twice. The decision is taken
            // under the readers lock: a reader that already returned the result skips the message,
            // one that still waits receives the result as a handoff, and one that ends without
            // returning it hands it back for delivery.
            let deliver = {
                let mut readers = lock(&manager.readers);
                let slot = readers.entry(generation).or_default();
                slot.decided = true;
                if slot.returned {
                    slot.returned = false;
                    false
                } else if slot.count > 0 && settled.background && !settled.quiet {
                    slot.handoff = Some(settled.clone());
                    false
                } else {
                    true
                }
            };
            if deliver {
                manager.deliver(&settled).await;
            }
            lock(&manager.cancelling).remove(&id);
            {
                let mut live = lock(&manager.live);
                if live
                    .get(&id)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    live.remove(&id);
                }
            }
            {
                let mut readers = lock(&manager.readers);
                if let Some(slot) = readers.get_mut(&generation) {
                    if slot.count == 0 && slot.handoff.is_none() {
                        readers.remove(&generation);
                    } else {
                        // The last reader removes it.
                        slot.finished = true;
                    }
                }
            }
            let _ = done_tx.send(true);
        });
    }

    async fn deliver(&self, settled: &TaskRecord) {
        if settled.background && !settled.quiet {
            let callback = lock(&self.on_settled).clone();
            let ack_callback = lock(&self.on_settled_ack).clone();
            if callback.is_none() && ack_callback.is_none() {
                return;
            }
            let text = self.envelope(settled);
            if let Some(callback) = callback {
                callback(settled, &text);
            }
            if let Some(ack_callback) = ack_callback {
                // A dropped sender also ends the wait: the waiter is released either way.
                let _ = ack_callback(settled, &text).await;
            }
        }
    }

    async fn execute(
        &self,
        mut record: TaskRecord,
        prompt: String,
        cancel: CancelToken,
        mut notes: Vec<String>,
    ) -> (TaskRecord, String) {
        let state = &self.options.state;
        let permit = match &self.slots {
            Some(slots) => {
                let slots = Arc::clone(slots);
                tokio::select! {
                    permit = slots.acquire_owned() => permit.ok(),
                    () = cancel.cancelled() => None,
                }
            }
            None => None,
        };
        if cancel.is_cancelled() {
            let settled = self.finish(
                record,
                &RunOutcome {
                    cancelled: true,
                    ..RunOutcome::default()
                },
                notes,
            );
            return (settled, prompt);
        }
        let mut prompt = prompt;
        {
            // The first run of a queued task carries the messages sent while it waited.
            let _io = lock(&self.io);
            if let Some(stored) = state.load(&record.id) {
                let texts: Vec<String> = stored
                    .pending_messages
                    .into_iter()
                    .map(|message| message.text)
                    .collect();
                if !texts.is_empty() {
                    prompt = format!("{prompt}\n\n{}", texts.join("\n\n"));
                }
            }
            record.pending_messages.clear();
            record.status = TaskStatus::Running;
            let _ = state.save(&record);
        }
        for observer in &self.options.observers {
            observer.started_in(&record, state);
        }
        // Read at every run, so a list a reload narrowed refuses an unlisted queued/resumed model
        // and scopes the child under the same live list.
        let scoped_models = match self
            .child_scope_for_run(record.owner_session.as_deref(), record.model.as_deref())
        {
            Ok(scope) => scope,
            Err(error) => {
                let outcome = RunOutcome {
                    error: Some(error),
                    ..RunOutcome::default()
                };
                drop(permit);
                return (self.finish(record, &outcome, notes), prompt);
            }
        };
        let mut cwd = record.cwd.clone();
        let mut workspace = None;
        if record.isolated
            && let Some(isolation) = &self.options.isolation
        {
            match isolation.prepare(&record.id, &record.cwd).await {
                Ok(prepared) => {
                    cwd.clone_from(&prepared.cwd);
                    workspace = Some(prepared);
                }
                Err(error) => {
                    let outcome = RunOutcome {
                        error: Some(format!("{} isolation failed: {error}", isolation.name())),
                        ..RunOutcome::default()
                    };
                    drop(permit);
                    return (self.finish(record, &outcome, notes), prompt);
                }
            }
        }
        let track_changes = !self.options.hooks.is_empty();
        let before = if track_changes {
            git_status(&cwd).await
        } else {
            None
        };
        let prompt_file = state.prompt_path(&record.id);
        let spec = RunSpec {
            task_id: record.id.clone(),
            session_id: record.session_id.clone(),
            cwd: cwd.clone(),
            prompt: prompt.clone(),
            system_prompt_file: prompt_file.is_file().then_some(prompt_file),
            model: record.model.clone(),
            thinking: record.thinking.clone(),
            scoped_models,
            tools: record.tools.clone(),
            exclude_tools: record.exclude_tools.clone(),
            depth: self.options.depth + 1,
            input_path: state.input_path(&record.id),
            output_path: state.output_path(&record.id),
            log_path: state.log_path(&record.id),
            sessions_dir: state.sessions_dir(),
            root_session: record.root_session.clone(),
            parent_session: record.owner_session.clone(),
            permissions: self.child_permissions(record.owner_session.as_deref()),
        };
        let pid_slot: Arc<Mutex<Option<(u32, u64)>>> = Arc::default();
        let pid_writer = Arc::clone(&pid_slot);
        let task_id = record.id.clone();
        let outcome = self
            .options
            .runner
            .run(
                &spec,
                cancel,
                Box::new(move |pid| {
                    let spawned_at = now_ms();
                    *lock(&pid_writer) = pid.map(|pid| (pid, spawned_at));
                    let _ = self.update(&task_id, |r| {
                        r.pid = pid;
                        r.pid_started_at_ms = pid.map(|_| spawned_at);
                    });
                }),
            )
            .await;
        let spawned = *lock(&pid_slot);
        record.pid = spawned.map(|(pid, _)| pid);
        record.pid_started_at_ms = spawned.map(|(_, at)| at);
        drop(permit);
        if let (Some(isolation), Some(workspace)) = (&self.options.isolation, &workspace) {
            match isolation.finish(workspace, outcome.succeeded()).await {
                Ok(Some(note)) => notes.push(note),
                Ok(None) => {}
                Err(error) => notes.push(format!("{} isolation: {error}", isolation.name())),
            }
        }
        if let (Some(before), Some(after)) = (
            before,
            if track_changes {
                git_status(&cwd).await
            } else {
                None
            },
        ) {
            record.changed_files = changed_files(&before, &after);
            if !record.changed_files.is_empty() {
                let mutation = Mutation {
                    tool_name: "task".into(),
                    tool_call_id: record.id.clone(),
                    cwd: cwd.clone(),
                    files: record.changed_files.clone(),
                };
                notes.extend(self.options.hooks.run(&mutation).await);
            }
        }
        (self.finish(record, &outcome, notes), prompt)
    }

    fn finish(
        &self,
        mut record: TaskRecord,
        outcome: &RunOutcome,
        notes: Vec<String>,
    ) -> TaskRecord {
        record.exit_code = outcome.exit_code;
        record.error.clone_from(&outcome.error);
        let cancel_reason = lock(&self.cancelling).get(&record.id).cloned();
        // A cancel recorded by another process (task-control.md §2) is final too.
        let cancelled_elsewhere = self
            .options
            .state
            .load(&record.id)
            .filter(|stored| stored.status == TaskStatus::Cancelled);
        if let Some(stored) = &cancelled_elsewhere {
            record.error.clone_from(&stored.error);
        }
        record.status =
            if outcome.cancelled || cancel_reason.is_some() || cancelled_elsewhere.is_some() {
                TaskStatus::Cancelled
            } else if outcome.succeeded() {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            };
        if let Some(Some(reason)) = cancel_reason {
            record.error = Some(reason);
        }
        if record.status == TaskStatus::Failed
            && let Some(error) = annotate(
                record.error.as_deref(),
                &self.options.state.read_log_tail(&record.id, 4_000),
                record.model.as_deref(),
            )
        {
            // task.md Delta D3: the remedy line for a credential failure.
            record.error = Some(error);
        }
        record.finished_at_ms = Some(now_ms());
        record.hook_notes = notes;
        if record.status == TaskStatus::Cancelled {
            // Cancel is final: the pending list is dropped with it.
            let _io = lock(&self.io);
            record.pending_messages.clear();
            let _ = self.options.state.save(&record);
        } else {
            self.persist(&record);
        }
        for observer in &self.options.observers {
            observer.finished_in(&record, &self.options.state);
        }
        record
    }

    /// After a run settled: decides each steering delivery written during the run from the
    /// child's transcript (task.md Delta D7), then starts the pending messages as one follow-up run
    /// (task-control.md §1, §1.1). Returns the next run, `None` when none follows; `settled` gets
    /// a note for each steer whose fate is uncertain.
    fn follow_up(&self, settled: &mut TaskRecord) -> Option<(TaskRecord, String)> {
        let written = lock(&self.steers).remove(&settled.id).unwrap_or_default();
        let transcript = self.transcript(settled);
        let mut reclaimed: Vec<PendingMessage> = Vec::new();
        let mut settled_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut act_on_received = false;
        let mut uncertain: Vec<String> = Vec::new();
        for steer in written {
            let present = steer.path.exists();
            let _ = std::fs::remove_file(&steer.path);
            let id = steer.message.id.clone();
            match transcript.as_ref().map(|t| t.admission(&id)) {
                Some(Admission::Answered) => {
                    settled_ids.insert(id);
                }
                Some(Admission::Unanswered) => {
                    settled_ids.insert(id);
                    act_on_received = true;
                }
                Some(Admission::NotAdmitted) => reclaimed.push(steer.message),
                None if present => reclaimed.push(steer.message),
                None => {
                    settled_ids.insert(id.clone());
                    uncertain.push(id);
                }
            }
        }
        if settled.status == TaskStatus::Cancelled
            || lock(&self.cancelling).contains_key(&settled.id)
        {
            return None;
        }
        let notes: Vec<String> = uncertain
            .iter()
            .map(|id| {
                format!(
                    "Steering message {id}: the child's transcript could not be read, so whether it was received is uncertain; it was not sent again."
                )
            })
            .collect();
        let result = self.update(&settled.id, |record| {
            record.hook_notes.extend(notes.iter().cloned());
            let notes_now = record.hook_notes.clone();
            record
                .pending_messages
                .retain(|message| !settled_ids.contains(&message.id));
            for message in reclaimed {
                if !record.pending_messages.iter().any(|m| m.id == message.id) {
                    record.pending_messages.push(message);
                }
            }
            drop_admitted(&mut record.pending_messages, transcript.as_ref());
            record
                .pending_messages
                .sort_by_key(|message| message.created_at);
            let mut texts: Vec<String> = std::mem::take(&mut record.pending_messages)
                .into_iter()
                .map(|message| message.text)
                .collect();
            if act_on_received {
                texts.insert(0, ACT_ON_RECEIVED.to_owned());
            }
            if texts.is_empty() {
                return (notes_now, Vec::new());
            }
            let background = record.background;
            prepare_next_run(record, background);
            (notes_now, texts)
        });
        let (record, (notes_now, texts)) = result.ok()?;
        settled.hook_notes = notes_now;
        (!texts.is_empty()).then(|| (record, texts.join("\n\n")))
    }

    /// Waits until `id` settles or `timeout` passes (`None` = no limit).
    async fn wait_until_done(&self, id: &str, timeout: Option<Duration>) {
        let receiver = lock(&self.live).get(id).map(|live| live.done.clone());
        if let Some(receiver) = receiver {
            wait_for_done(receiver, timeout).await;
        }
    }

    /// Waits until `id` settles or `timeout` passes (`None` = no limit); returns the current
    /// record.
    pub async fn wait(&self, id: &str, timeout: Option<Duration>) -> Option<TaskRecord> {
        self.wait_until_done(id, timeout).await;
        self.get(id)
    }

    /// [`TaskManager::wait`] for a caller that returns the settled result itself (`task_output`
    /// with `wait`): if the run settles while it waits, the result is not also delivered to the
    /// parent as a message. A wait that ends without returning the settled result (timeout,
    /// cancelled call) leaves it to that delivery.
    pub async fn wait_for_reader(
        self: &Arc<Self>,
        id: &str,
        timeout: Option<Duration>,
    ) -> Option<TaskRecord> {
        let Some((mut reader, done)) = Reader::new(self, id) else {
            return self.get(id);
        };
        wait_for_done(done, timeout).await;
        // Load the record while still registered: a settle that saved its result but has not
        // decided about delivery yet sees this reader and hands the result over instead of
        // delivering it.
        let record = self.get(id);
        if let Some(current) = &record
            && !current.status.is_active()
            && current.background
            && !current.quiet
            && let Some(handed) = reader.claim()
        {
            // The result of the launch this reader waited on, also when a resumed run of the same
            // id has replaced the stored record meanwhile.
            return Some(handed);
        }
        record
    }

    /// Starts a foreground task and waits for its envelope.
    ///
    /// # Errors
    /// See [`TaskManager::start`].
    pub async fn run(
        self: &Arc<Self>,
        request: SpawnRequest,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let record = self.start(request)?;
        tokio::select! {
            _ = self.wait(&record.id, None) => {}
            () = cancel.cancelled() => {
                self.cancel(&record.id);
                let _ = self.wait(&record.id, Some(Duration::from_secs(10))).await;
            }
        }
        self.result_text(&record.id)
            .ok_or_else(|| format!("task {} disappeared", record.id))
    }

    /// Active background tasks that `session_id` spawned at or after `since_ms` (Unix ms).
    pub fn background_jobs_of(&self, session_id: &str, since_ms: u64) -> Vec<TaskRecord> {
        self.list()
            .into_iter()
            .filter(|record| {
                record.background
                    && record.status.is_active()
                    && record.owner_session.as_deref() == Some(session_id)
                    && record.started_at_ms >= since_ms
            })
            .collect()
    }

    /// Cancels `job_id` when it is one of [`Self::background_jobs_of`] `session_id`; `false`
    /// otherwise, and when it could not be stopped.
    pub fn stop_background_job(&self, session_id: &str, job_id: &str) -> bool {
        let owned = self
            .background_jobs_of(session_id, 0)
            .iter()
            .any(|record| record.id == job_id);
        owned && self.try_cancel(job_id).is_ok()
    }

    /// Cancels `id`: a run owned here is stopped through its token; an orphaned running child
    /// (owned by an ended process) is signalled directly. Returns a status message.
    pub fn cancel(&self, id: &str) -> String {
        self.try_cancel(id).unwrap_or_else(|refused| refused)
    }

    /// [`Self::cancel`], with the status message of a run that could not be cancelled as the error.
    ///
    /// # Errors
    /// The run was not cancelled and may still be going on; a later cancel tries again.
    pub fn try_cancel(&self, id: &str) -> Result<String, String> {
        if let Some(live) = lock(&self.live).get(id) {
            live.cancel.cancel();
            return Ok(format!("Cancelling task {id}"));
        }
        let Some(record) = self.options.state.load(id) else {
            return Ok(format!("Unknown task \"{id}\""));
        };
        if !record.status.is_active() {
            return Ok(format!("Task {id} is already {}", record.status.as_str()));
        }
        match self.cancel_orphan(&record, record.error.clone(), terminate) {
            Ok(_) => Ok(format!("Cancelled task {id}")),
            Err(error) => Err(format!("Task {id} could not be cancelled: {error}")),
        }
    }

    /// Cancels a run owned by another process (running) or by none (interrupted), ending its child
    /// through `end`. The pid is signalled only while it is still this task's child (task.md Delta
    /// D8). `reason` becomes the error of the record. Returns the number of dropped messages and
    /// whether a child was signalled.
    ///
    /// # Errors
    /// The child was not ended: the record stays as it is, so a later cancel tries again. Or the
    /// record could not be saved.
    pub(crate) fn cancel_orphan(
        &self,
        record: &TaskRecord,
        reason: Option<String>,
        end: impl FnOnce(u32) -> std::io::Result<()>,
    ) -> Result<(usize, bool), String> {
        let child = record.pid.filter(|_| is_task_child(record));
        if let Some(pid) = child {
            end(pid).map_err(|error| format!("its process {pid} was not stopped: {error}"))?;
        }
        let (_, dropped) = self.update(&record.id, |stored| {
            let dropped = stored.pending_messages.len();
            stored.pending_messages.clear();
            stored.status = TaskStatus::Cancelled;
            stored.error = reason;
            stored.finished_at_ms = Some(now_ms());
            dropped
        })?;
        Ok((dropped, child.is_some()))
    }
}

/// Drops pending entries whose id the child's transcript already holds (a steer recorded before
/// the parent restarted; task.md Delta D7).
fn drop_admitted(pending: &mut Vec<PendingMessage>, transcript: Option<&Transcript>) {
    if let Some(transcript) = transcript {
        pending.retain(|message| transcript.admission(&message.id) == Admission::NotAdmitted);
    }
}

/// Resets `record` for another run in the same session.
fn prepare_next_run(record: &mut TaskRecord, background: bool) {
    record.status = TaskStatus::Queued;
    record.runs += 1;
    record.background = background;
    record.pid = None;
    record.pid_started_at_ms = None;
    record.exit_code = None;
    record.error = None;
    record.failure_kind = None;
    record.started_at_ms = now_ms();
    record.finished_at_ms = None;
    record.changed_files.clear();
    record.hook_notes.clear();
}

/// Tells process `pid` to stop. On Unix a child mhc then stops its own commands and servers; on
/// Windows the whole tree is ended here, and the call returns when that is done.
///
/// # Errors
/// The system refused. A process that is already gone is a success.
#[cfg(unix)]
pub(crate) fn terminate(pid: u32) -> std::io::Result<()> {
    let raw = i32::try_from(pid).map_err(std::io::Error::other)?;
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(raw),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub(crate) fn terminate(pid: u32) -> std::io::Result<()> {
    use maho_support::process_probe::{ProcessProbe, probe};
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    // taskkill also fails for a process that is gone.
    if status.success() || probe(pid) == ProcessProbe::Dead {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("taskkill failed: {status}")))
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn terminate(_pid: u32) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use crate::runner::BoxFuture;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Writes `echo:<prompt>` as the output; prompts starting with `fail` exit 3, `wait` blocks
    /// until cancelled.
    #[derive(Default)]
    struct FakeRunner {
        running: AtomicUsize,
        peak: AtomicUsize,
        specs: Mutex<Vec<RunSpec>>,
        /// When set, a finishing run waits for a permit here and keeps its concurrency slot.
        gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    }

    impl TaskRunner for FakeRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                lock(&self.specs).push(spec.clone());
                on_start(Some(1));
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                let outcome = if spec.prompt.starts_with("wait") {
                    cancel.cancelled().await;
                    RunOutcome {
                        cancelled: true,
                        ..RunOutcome::default()
                    }
                } else {
                    let gate = lock(&self.gate).clone();
                    if let Some(gate) = gate {
                        // Wait for the test to open the gate; the permit is consumed, not returned.
                        gate.acquire().await.expect("gate permit").forget();
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt))
                        .expect("out");
                    let code = if spec.prompt.starts_with("fail") {
                        3
                    } else {
                        0
                    };
                    RunOutcome {
                        exit_code: Some(code),
                        ..RunOutcome::default()
                    }
                };
                self.running.fetch_sub(1, Ordering::SeqCst);
                outcome
            })
        }
    }

    fn manager(dir: &Path, concurrency: usize) -> (Arc<TaskManager>, Arc<FakeRunner>) {
        let runner = Arc::new(FakeRunner::default());
        let settings = TaskSettings {
            concurrency,
            ..TaskSettings::default()
        };
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.join("state")),
            settings,
            runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        (manager, runner)
    }

    fn request(dir: &Path, task: &str, background: bool) -> SpawnRequest {
        SpawnRequest {
            agent: bundled_agents().remove(0),
            task: task.to_owned(),
            context: None,
            name: Some("Job".into()),
            choice: ModelChoice {
                model: Some("p/m".into()),
                ..ModelChoice::default()
            },
            cwd: dir.to_path_buf(),
            background,
            isolated: false,
            group: None,
            pane: None,
            quiet: false,
            owner_session: None,
            root_session: None,
        }
    }

    #[tokio::test]
    async fn foreground_run_returns_envelope() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let mut req = request(dir.path(), "do the thing", false);
        req.context = Some("shared".into());
        let text = manager
            .run(req, &CancelToken::default())
            .await
            .expect("run");
        assert!(text.contains("status=\"completed\""), "{text}");
        assert!(
            text.contains("echo:# Context\nshared\n\n# Task\ndo the thing"),
            "{text}"
        );
        let spec = lock(&runner.specs)[0].clone();
        assert_eq!(spec.depth, 1);
        assert_eq!(spec.model.as_deref(), Some("p/m"));
        assert!(spec.system_prompt_file.is_some());
        let record = manager.get("Job").expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert_eq!(record.exit_code, Some(0));
    }

    #[tokio::test]
    async fn independent_managers_reserve_distinct_task_ids() {
        let dir = tempfile::tempdir().expect("tmp");
        let (first, _) = manager(dir.path(), 1);
        let (second, _) = manager(dir.path(), 1);
        let a = first
            .start(request(dir.path(), "wait first", true))
            .expect("first start");
        let b = second
            .start(request(dir.path(), "wait second", true))
            .expect("second start");

        assert_eq!(a.id, "Job");
        assert_eq!(b.id, "Job-2");
        assert_eq!(
            first.state().load(&a.id).expect("first record").session_id,
            a.session_id
        );
        assert_eq!(
            second
                .state()
                .load(&b.id)
                .expect("second record")
                .session_id,
            b.session_id
        );
        first.cancel(&a.id);
        second.cancel(&b.id);
        assert_eq!(
            first
                .wait(&a.id, Some(Duration::from_secs(5)))
                .await
                .expect("first")
                .status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            second
                .wait(&b.id, Some(Duration::from_secs(5)))
                .await
                .expect("second")
                .status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn background_concurrency_delivery_and_resume() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, text| {
            assert!(text.contains(&record.id));
            lock(&sink).push(record.id.clone());
        })));
        let ids: Vec<String> = (0..4)
            .map(|i| {
                manager
                    .start(request(dir.path(), &format!("job {i}"), true))
                    .expect("start")
                    .id
            })
            .collect();
        assert_eq!(ids, ["Job", "Job-2", "Job-3", "Job-4"]);
        for id in &ids {
            let record = manager
                .wait(id, Some(Duration::from_secs(5)))
                .await
                .expect("record");
            assert_eq!(record.status, TaskStatus::Completed);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(runner.peak.load(Ordering::SeqCst), 2);
        assert_eq!(lock(&delivered).len(), 4);

        let session = manager.get("Job").expect("record").session_id;
        let resumed = manager.resume("Job", Some("more"), false).expect("resume");
        assert_eq!(resumed.runs, 2);
        let record = manager
            .wait("Job", Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert_eq!(record.session_id, session);
        assert_eq!(manager.state().read_output("Job"), "echo:more");
        let last = lock(&runner.specs).last().cloned().expect("spec");
        assert_eq!(last.session_id, session);
        assert_eq!(manager.list().len(), 4);
    }

    /// A background result that a waiting `task_output` returns is not delivered again as a
    /// message; one nobody waits on still is.
    #[tokio::test]
    async fn a_result_returned_to_a_waiting_reader_is_not_delivered_again() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "read by task_output", true))
            .expect("start")
            .id;
        let reader = manager.wait_for_reader(&read, Some(Duration::from_secs(5)));
        tokio::pin!(reader);
        // Poll the waiting call once so its reader is registered before the run may settle.
        std::future::poll_fn(|cx| {
            assert!(reader.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        gate.add_permits(1);
        let record = reader.await.expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert!(lock(&delivered).is_empty(), "{:?}", lock(&delivered));

        let unread = manager
            .start(request(dir.path(), "nobody waits", true))
            .expect("start")
            .id;
        gate.add_permits(1);
        manager
            .wait(&unread, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(*lock(&delivered), [unread]);
    }

    /// A wait that times out before the run settles does not swallow the result: the run still
    /// delivers it as a message once it settles.
    #[tokio::test]
    async fn a_reader_that_times_out_leaves_the_result_to_delivery() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "times out first", true))
            .expect("start")
            .id;
        let record = manager
            .wait_for_reader(&read, Some(Duration::from_millis(10)))
            .await
            .expect("record");
        assert!(record.status.is_active(), "{:?}", record.status);
        gate.add_permits(1);
        let settled = manager
            .wait(&read, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
        assert_eq!(*lock(&delivered), [read]);
    }

    /// A waiting call cancelled before the run settles does not swallow the result either.
    #[tokio::test]
    async fn a_cancelled_reader_leaves_the_result_to_delivery() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "reader cancelled", true))
            .expect("start")
            .id;
        let mut reader = Box::pin(manager.wait_for_reader(&read, Some(Duration::from_secs(5))));
        std::future::poll_fn(|cx| {
            assert!(reader.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(reader);
        gate.add_permits(1);
        let settled = manager
            .wait(&read, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
        assert_eq!(*lock(&delivered), [read]);
    }

    /// A wait cancelled after the settle handed the result over but before the call returned it
    /// delivers the result instead of losing it.
    #[tokio::test]
    async fn a_reader_cancelled_after_the_settle_delivers_the_handoff() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        let notify = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&notify);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
            signal.notify_one();
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "handed over", true))
            .expect("start")
            .id;
        let mut reader = Box::pin(manager.wait_for_reader(&read, Some(Duration::from_secs(5))));
        std::future::poll_fn(|cx| {
            assert!(reader.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        gate.add_permits(1);
        // `wait` returns once the run settled, after the settle handed the result to the reader.
        let settled = manager
            .wait(&read, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
        assert!(lock(&delivered).is_empty(), "{:?}", lock(&delivered));
        drop(reader);
        tokio::time::timeout(Duration::from_secs(5), notify.notified())
            .await
            .expect("delivery");
        assert_eq!(*lock(&delivered), [read]);
    }

    /// Waiting readers share a result: it stays undelivered while one of them still waits, and
    /// the reader entry goes away once the last one leaves.
    #[tokio::test]
    async fn two_readers_share_one_result_and_the_last_reader_removes_the_entry() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "two readers", true))
            .expect("start")
            .id;
        let mut first = Box::pin(manager.wait_for_reader(&read, Some(Duration::from_secs(5))));
        let mut second = Box::pin(manager.wait_for_reader(&read, Some(Duration::from_secs(5))));
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(
            lock(&manager.readers)
                .values()
                .map(|slot| slot.count)
                .collect::<Vec<_>>(),
            [2]
        );
        drop(first);
        assert_eq!(
            lock(&manager.readers)
                .values()
                .map(|slot| slot.count)
                .collect::<Vec<_>>(),
            [1]
        );
        gate.add_permits(1);
        let record = second.await.expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert!(lock(&delivered).is_empty(), "{:?}", lock(&delivered));
        assert!(lock(&manager.readers).is_empty());
    }

    /// Readers that join a run after its settle decided to deliver, while that delivery still
    /// waits for its ack, leave no reader slot behind, so a resumed run is delivered as usual.
    #[tokio::test]
    async fn readers_joining_after_the_delivery_decision_leave_no_slot_behind() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<u32>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_rx = Mutex::new(Some(release_rx));
        manager.set_on_settled_ack(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.runs);
            if let Some(started) = lock(&started_tx).take() {
                started.send(()).expect("delivery started");
            }
            // The first delivery waits for the test; later ones are acked at once.
            lock(&release_rx).take().unwrap_or_else(|| {
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                ack_tx.send(()).expect("ack");
                ack_rx
            })
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let id = manager
            .start(request(dir.path(), "late readers", true))
            .expect("start")
            .id;
        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("delivery")
            .expect("delivery started");
        // The settle decided to deliver and waits for the ack while the run is still live; each
        // reader finds the saved result without waiting.
        for _ in 0..2 {
            let record = manager
                .wait_for_reader(&id, Some(Duration::ZERO))
                .await
                .expect("record");
            assert_eq!(record.status, TaskStatus::Completed);
        }
        release_tx.send(()).expect("release");
        let first = manager
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert!(lock(&manager.readers).is_empty());

        manager.resume(&id, None, true).expect("resume");
        gate.add_permits(1);
        let resumed = manager
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(resumed.status, TaskStatus::Completed);
        assert_ne!(resumed.runs, first.runs);
        assert_eq!(*lock(&delivered), [first.runs, resumed.runs]);
        assert!(lock(&manager.readers).is_empty());
    }

    /// A resumed run of the same id has its own reader slot: a reader still holding the first
    /// run's handed-over result returns that result, and the resumed run is delivered as usual.
    #[tokio::test]
    async fn a_resumed_run_does_not_take_over_the_handoff_of_the_previous_run() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<u32>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.runs);
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let id = manager
            .start(request(dir.path(), "resumed under a reader", true))
            .expect("start")
            .id;
        let mut reader = Box::pin(manager.wait_for_reader(&id, Some(Duration::from_secs(5))));
        std::future::poll_fn(|cx| {
            assert!(reader.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        gate.add_permits(1);
        let first = manager
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(first.status, TaskStatus::Completed);
        assert!(lock(&delivered).is_empty(), "{:?}", lock(&delivered));

        // The reader has not returned the handed-over result yet when the task is resumed.
        manager.resume(&id, None, true).expect("resume");
        gate.add_permits(1);
        let second = manager
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(second.status, TaskStatus::Completed);
        assert_eq!(*lock(&delivered), [second.runs]);

        let returned = reader.await.expect("record");
        assert_eq!(returned.runs, first.runs);
        assert_ne!(returned.runs, second.runs);
        assert_eq!(*lock(&delivered), [second.runs]);
        assert!(lock(&manager.readers).is_empty());
    }

    #[tokio::test]
    async fn failure_cancel_and_isolation() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 0);
        let text = manager
            .run(
                request(dir.path(), "fail now", false),
                &CancelToken::default(),
            )
            .await
            .expect("run");
        assert!(text.contains("failed (exit 3)"), "{text}");

        let record = manager
            .start(request(dir.path(), "wait forever", true))
            .expect("start");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(manager.resume(&record.id, None, false).is_err());
        assert!(manager.cancel(&record.id).starts_with("Cancelling"));
        let record = manager
            .wait(&record.id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(record.status, TaskStatus::Cancelled);
        assert!(manager.cancel(&record.id).contains("already cancelled"));
        assert!(manager.cancel("nope").starts_with("Unknown"));

        let mut isolated = request(dir.path(), "x", false);
        isolated.isolated = true;
        assert!(manager.start(isolated).is_err());
    }

    /// The child is a real one, so that the cancel gets as far as ending it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_kill_leaves_the_task_running() {
        use std::io::BufRead;
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let mut child = std::process::Command::new("sh")
            .args(["-c", "echo ready; read _", "--session-id", "refused"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        // The line proves that the command line is the one of the shell.
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut ready)
            .expect("ready");
        let mut record = crate::record::sample("Refused");
        record.session_id = "refused".into();
        record.pid = Some(child.id());
        manager.state().save(&record).expect("save");

        let refused = manager.cancel_orphan(&record, None, |_| {
            Err(std::io::ErrorKind::PermissionDenied.into())
        });
        let kept = manager.get("Refused").expect("record");
        let cancelled = manager.cancel_orphan(&record, None, terminate);
        // Ended before the assertions, so that a failing one leaves no process.
        drop(child.stdin.take());
        child.wait().expect("wait");

        assert_eq!(
            refused,
            Err(format!(
                "its process {} was not stopped: permission denied",
                child.id()
            ))
        );
        assert_eq!(kept.status, TaskStatus::Running);
        assert_eq!(cancelled, Ok((0, true)));
        assert_eq!(
            manager.get("Refused").expect("record").status,
            TaskStatus::Cancelled
        );
    }

    /// The reason of an earlier interruption stays readable after a cancel without a reason.
    #[tokio::test]
    async fn cancelling_an_orphan_keeps_its_error() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let mut record = crate::record::sample("Failed");
        record.pid = None;
        record.error = Some("the owner ended".into());
        manager.state().save(&record).expect("save");
        assert_eq!(
            manager.try_cancel("Failed"),
            Ok("Cancelled task Failed".to_owned())
        );
        let cancelled = manager.get("Failed").expect("record");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(cancelled.error.as_deref(), Some("the owner ended"));
    }

    #[tokio::test]
    async fn orphaned_records_become_interrupted() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let mut record = crate::record::sample("Old");
        record.pid = None;
        manager.state().save(&record).expect("save");
        assert_eq!(
            manager.get("Old").expect("record").status,
            TaskStatus::Interrupted
        );
        let text = manager.result_text("Old").expect("text");
        assert!(text.contains("status=\"interrupted\""));
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl TaskObserver for Seen {
        fn started_in(&self, record: &TaskRecord, state: &StateDir) {
            let log = state.log_path(&record.id);
            lock(&self.0).push(format!(
                "start {} {}",
                record.id,
                log.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
        }
        fn finished(&self, record: &TaskRecord) {
            lock(&self.0).push(format!("finish {} {}", record.id, record.status.as_str()));
        }
    }

    #[tokio::test]
    async fn observers_group_and_quiet_delivery() {
        let dir = tempfile::tempdir().expect("tmp");
        let seen = Arc::new(Seen::default());
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::new(FakeRunner::default()),
            isolation: None,
            observers: vec![Arc::clone(&seen) as Arc<dyn TaskObserver>],
            hooks: HookChain::default(),
            depth: 0,
        });
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone())
        })));
        let mut quiet = request(dir.path(), "q", true);
        quiet.name = Some("Quiet".into());
        quiet.group = Some("crew".into());
        quiet.quiet = true;
        let loud = request(dir.path(), "l", true);
        manager.start(quiet).expect("start");
        manager.start(loud).expect("start");
        for id in ["Quiet", "Job"] {
            manager
                .wait(id, Some(Duration::from_secs(5)))
                .await
                .expect("record");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*lock(&delivered), ["Job"]);
        let record = manager.get("Quiet").expect("record");
        assert_eq!(record.group.as_deref(), Some("crew"));
        assert!(record.quiet);
        let events = lock(&seen.0).clone();
        assert!(
            events.contains(&"start Quiet Quiet.log".to_owned()),
            "{events:?}"
        );
        assert!(
            events.contains(&"finish Job completed".to_owned()),
            "{events:?}"
        );
        let stored = std::fs::read_to_string(manager.state().record_path("Job")).expect("json");
        assert!(
            !stored.contains("\"quiet\"") && !stored.contains("\"group\""),
            "{stored}"
        );
    }

    #[test]
    fn porcelain_diff() {
        let before: BTreeSet<String> = [" M a.rs".to_owned()].into();
        let after: BTreeSet<String> = [" M a.rs", "?? b.rs", "R  c.rs -> d.rs"]
            .map(str::to_owned)
            .into();
        assert_eq!(changed_files(&before, &after), ["b.rs", "d.rs"]);
    }

    struct CancelBeforeStartRunner {
        state: StateDir,
    }

    impl TaskRunner for CancelBeforeStartRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            _cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                if let Some(mut record) = self.state.load(&spec.task_id) {
                    record.status = TaskStatus::Cancelled;
                    let _ = self.state.save(&record);
                }
                on_start(Some(42));
                std::fs::write(&spec.output_path, "echo:done").expect("out");
                RunOutcome {
                    exit_code: Some(0),
                    ..RunOutcome::default()
                }
            })
        }
    }

    #[tokio::test]
    async fn on_start_does_not_overwrite_cancelled_status() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path().join("state"));
        let runner = Arc::new(CancelBeforeStartRunner {
            state: state.clone(),
        });
        let manager = TaskManager::new(TaskManagerOptions {
            state,
            settings: TaskSettings::default(),
            runner: runner as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let req = request(dir.path(), "test task", false);
        let _ = manager.run(req, &CancelToken::default()).await;
        let record = manager.get("Job").expect("record");
        assert_eq!(record.status, TaskStatus::Cancelled);
        assert_eq!(record.pid, Some(42));
    }
}
