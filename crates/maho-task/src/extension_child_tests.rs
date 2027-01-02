//! What a session hands the children it starts: its permission mode and tool exclusions, read when
//! each run starts. Runs are driven by a fake runner; every wait is on an exact event with a
//! bounded timeout.
use super::*;
use crate::record::TaskRecord;
use crate::runner::{BoxFuture, ProcessRunner, RunOutcome, RunSpec};
use maho_ext_api::{
    ExtensionActions, ExtensionFailure, ExtensionSessionProfile, LoadedExtension,
    SendUserMessageOptions, ToolInfo, UserMessageContent,
};
use tokio::sync::mpsc;

const LIMIT: Duration = Duration::from_secs(10);

/// Writes `echo:<prompt>` and exits 0; a prompt containing `hold` first waits for
/// [`Fake::release`] (or a cancel). Each run's spec is kept and its task id reported on `started`.
struct Fake {
    specs: Mutex<Vec<RunSpec>>,
    started: mpsc::UnboundedSender<String>,
    release: tokio::sync::Semaphore,
}

impl TaskRunner for Fake {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            on_start(None);
            lock(&self.specs).push(spec.clone());
            let _ = self.started.send(spec.task_id.clone());
            if spec.prompt.contains("hold") {
                tokio::select! {
                    permit = self.release.acquire() => permit.expect("semaphore open").forget(),
                    () = cancel.cancelled() => {
                        return RunOutcome { cancelled: true, ..RunOutcome::default() };
                    }
                }
            }
            std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt)).expect("output");
            RunOutcome {
                exit_code: Some(0),
                ..RunOutcome::default()
            }
        })
    }
}

fn config(dir: &Path, runner: Arc<dyn TaskRunner>) -> TaskExtension {
    TaskExtension {
        agent_dir: Some(dir.join("agent")),
        runner,
        available_models: Arc::new(|| vec!["p/m".to_owned()]),
        isolation: None,
        observers: Vec::new(),
        hooks: HookChain::default(),
        addons: Vec::new(),
        project_trusted: false,
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    scope: TaskScope,
    fake: Arc<Fake>,
    started: mpsc::UnboundedReceiver<String>,
}

impl Harness {
    /// A session with the configuration `view` and `runtime` (its flags), as a live session has.
    fn with_runtime(view: Value, runtime: ExtensionRuntime) -> Self {
        let dir = tempfile::tempdir().expect("tmp");
        let (sender, started) = mpsc::unbounded_channel();
        let fake = Arc::new(Fake {
            specs: Mutex::default(),
            started: sender,
            release: tokio::sync::Semaphore::new(0),
        });
        let runner: Arc<dyn TaskRunner> = fake.clone();
        let mut scope = TaskScope::detached(
            config(dir.path(), runner),
            dir.path().to_path_buf(),
            "S",
            view,
        );
        Arc::get_mut(&mut scope.shared)
            .expect("a new scope is not shared yet")
            .runtime = Some(runtime);
        Self {
            _dir: dir,
            scope,
            fake,
            started,
        }
    }

    /// Starts `task` on `p/m` from the session's `task`-shaped request; returns its id.
    fn start(&self, task: &str) -> String {
        let request = self
            .scope
            .request(&json!({"task": task, "model": "p/m"}), None)
            .expect("request");
        self.scope.manager().start(request).expect("start").id
    }

    async fn settle(&self, id: &str) -> TaskRecord {
        let record = tokio::time::timeout(LIMIT, self.scope.manager().wait(id, Some(LIMIT)))
            .await
            .expect("settled in time")
            .expect("record");
        assert!(!record.status.is_active(), "{id} still {:?}", record.status);
        record
    }

    async fn next_start(&mut self) -> String {
        tokio::time::timeout(LIMIT, self.started.recv())
            .await
            .expect("a run started in time")
            .expect("runner alive")
    }

    fn spec_of(&self, id: &str) -> RunSpec {
        lock(&self.fake.specs)
            .iter()
            .rev()
            .find(|spec| spec.task_id == id)
            .cloned()
            .expect("run spec")
    }
}

fn argv(spec: &RunSpec) -> Vec<String> {
    ProcessRunner::args(spec)
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn value_of(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg == flag)?;
    Some(args[at + 1].clone())
}

/// F4: a child runs under the permission preset and rules of the session that started it, read
/// when each run starts, so neither the first run nor a resume escapes a stricter mode.
#[tokio::test]
async fn children_inherit_the_session_permission_mode() {
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    runtime.set_flag(
        PERMISSION_RULES_FLAG,
        FlagValue::String("bash=deny,edit=ask".into()),
    );
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("where is it");
    harness.settle(&id).await;
    let args = argv(&harness.spec_of(&id));
    assert_eq!(
        value_of(&args, "--permission-preset").as_deref(),
        Some("read-only")
    );
    assert_eq!(
        value_of(&args, "--permission").as_deref(),
        Some("bash=deny,edit=ask")
    );

    runtime.set_flag(PERMISSION_PRESET_FLAG, FlagValue::String("ask".into()));
    // A handle taken before the change: `scope.manager()` would register a fresh source and
    // hide whether the registered one reads live.
    let manager = harness.scope.manager();
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    assert_eq!(
        value_of(&argv(&harness.spec_of(&id)), "--permission-preset").as_deref(),
        Some("ask")
    );
}

/// A queued run takes the mode in force when it starts, not when it was queued. No call to
/// `Shared::manager` happens after the change, so only the source's own live read can see it.
#[tokio::test]
async fn a_queued_run_reads_the_mode_when_it_starts() {
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    let mut harness =
        Harness::with_runtime(json!({"task": {"default_concurrency": 1}}), runtime.clone());
    let first_id = harness.start("hold the only slot");
    assert_eq!(harness.next_start().await, first_id);
    let second_id = harness.start("wait for a slot");
    let manager = harness.scope.manager();
    // Let the queued run's own task reach its slot wait before the mode changes, so a read
    // taken anywhere before the slot is granted sees the old mode.
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
    runtime.set_flag(PERMISSION_PRESET_FLAG, FlagValue::String("ask".into()));
    harness.fake.release.add_permits(1);
    tokio::time::timeout(LIMIT, manager.wait(&first_id, Some(LIMIT)))
        .await
        .expect("first settled");
    tokio::time::timeout(LIMIT, manager.wait(&second_id, Some(LIMIT)))
        .await
        .expect("second settled");
    assert_eq!(
        harness.spec_of(&first_id).permissions.preset.as_deref(),
        Some("read-only")
    );
    assert_eq!(
        harness.spec_of(&second_id).permissions.preset.as_deref(),
        Some("ask")
    );
}

/// A manager handle taken while the runtime was live keeps the last mode once it is retired.
#[tokio::test]
async fn a_retired_runtime_keeps_the_last_mode() {
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("first");
    harness.settle(&id).await;
    let manager = harness.scope.manager();
    runtime.invalidate("session replaced");
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    assert_eq!(
        harness.spec_of(&id).permissions.preset.as_deref(),
        Some("read-only")
    );
}

/// NF-1: an extension instance whose runtime a reload retired asks for the manager (as the
/// process-wide workflow scheduler does); it must not replace the live source with an empty one.
#[tokio::test]
async fn a_stale_registration_after_retirement_keeps_the_mode() {
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("first");
    harness.settle(&id).await;
    runtime.invalidate("session replaced");
    let manager = harness.scope.manager();
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    assert_eq!(
        harness.spec_of(&id).permissions.preset.as_deref(),
        Some("read-only")
    );
}

/// The session's `--exclude-tools` entries as the bound session reports them.
struct Excluding(Vec<String>);

impl ExtensionActions for Excluding {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<Value>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(self.0.clone())
    }
}

/// A child inherits the parent's `--exclude-tools` (GOAT's `computer` ban), added to the
/// exclusions of its own agent definition.
#[tokio::test]
async fn children_inherit_the_session_tool_exclusions() {
    let runtime = ExtensionRuntime::default();
    runtime.bind(Arc::new(Excluding(vec![
        "computer".into(),
        "computer_*".into(),
        "bash".into(),
    ])));
    let harness = Harness::with_runtime(
        json!({"agents": {"task": {"disallowed_tools": ["bash", "eval"]}}}),
        runtime,
    );
    let id = harness.start("where is it");
    harness.settle(&id).await;
    let args = argv(&harness.spec_of(&id));
    let at = args
        .iter()
        .position(|arg| arg == "--exclude-tools")
        .expect("--exclude-tools");
    let excluded: Vec<&str> = args[at + 1].split(',').collect();
    for tool in ["bash", "eval", "computer", "computer_*"] {
        assert_eq!(
            excluded.iter().filter(|name| **name == tool).count(),
            1,
            "{tool} in {excluded:?}"
        );
    }
}

/// The real process runner: argv at the exec boundary carries the mode, nothing of
/// `--mcp-config` and not the prompt, which arrives on stdin.
#[cfg(unix)]
#[tokio::test]
async fn the_real_child_argv_has_the_mode_and_no_mcp_config() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tmp");
    let dump = dir.path().join("argv.txt");
    let input = dir.path().join("stdin.txt");
    let script = dir.path().join("fake-mhc.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\ncat > '{}'\nprintf done\n",
            dump.display(),
            input.display()
        ),
    )
    .expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let runtime = ExtensionRuntime::default();
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    runtime.set_flag(
        PERMISSION_RULES_FLAG,
        FlagValue::String("bash=deny,edit=ask".into()),
    );
    runtime.set_flag(
        "mcp-config",
        FlagValue::String("/run/sentinel-token-file.json".into()),
    );
    let config = TaskExtension {
        agent_dir: Some(dir.path().join("agent")),
        runner: Arc::new(ProcessRunner::new(&script)),
        available_models: Arc::new(|| vec!["p/m".to_owned()]),
        isolation: None,
        observers: Vec::new(),
        hooks: HookChain::default(),
        addons: Vec::new(),
        project_trusted: false,
    };
    let mut scope = TaskScope::detached(
        config,
        dir.path().to_path_buf(),
        "S",
        json!({"task": {"state_dir": dir.path().join("state")}}),
    );
    Arc::get_mut(&mut scope.shared).expect("unshared").runtime = Some(runtime);
    let result = run_task_tool(
        Arc::clone(&scope.shared),
        json!({"task": "where is it", "model": "p/m"}),
        (*scope.info).clone(),
        CancelToken::default(),
    )
    .await
    .expect("task");
    let ids = result
        .details
        .as_ref()
        .and_then(|details| details.get("ids"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let id = ids.first().and_then(Value::as_str).expect("id");
    let record = tokio::time::timeout(LIMIT, scope.manager().wait(id, Some(LIMIT)))
        .await
        .expect("in time")
        .expect("record");
    assert!(!record.status.is_active());
    let argv_text = std::fs::read_to_string(&dump).expect("argv dump");
    let lines: Vec<&str> = argv_text.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "--permission-preset")
        .expect("preset flag");
    assert_eq!(
        &lines[at..at + 4],
        [
            "--permission-preset",
            "read-only",
            "--permission",
            "bash=deny,edit=ask"
        ]
    );
    let input = std::fs::read_to_string(&input).expect("stdin dump");
    assert_eq!(input, "where is it");
    assert!(!argv_text.contains("where is it"), "{argv_text}");
    assert!(
        !argv_text.contains("mcp-config") && !argv_text.contains("sentinel-token-file"),
        "{argv_text}"
    );
}

struct Sink {
    sent: Mutex<Vec<(CustomMessage, SendMessageOptions)>>,
    signal: mpsc::UnboundedSender<()>,
}

impl Sink {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
        let (signal, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                sent: Mutex::default(),
                signal,
            }),
            rx,
        )
    }
}

impl ExtensionActions for Sink {
    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        lock(&self.sent).push((message, options));
        let _ = self.signal.send(());
        Ok(())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<Value>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
}

struct RecordingSteer(&'static str);

impl crate::control::SteerChannel for RecordingSteer {
    fn steer(&self, _: &str, _: &str, _: &str) -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from(self.0))
    }
}

fn shared_with(
    dir: &Path,
    runner: Arc<dyn TaskRunner>,
    sink: &Arc<Sink>,
    steer: Option<Arc<dyn crate::control::SteerChannel>>,
) -> Arc<Shared> {
    let runtime = ExtensionRuntime::default();
    runtime.bind(Arc::clone(sink) as Arc<dyn ExtensionActions>);
    let sender = Arc::new(ExtensionApi::new(
        LoadedExtension::new("task", dir.to_path_buf(), Default::default()),
        ExtensionSessionProfile::default(),
        Default::default(),
        runtime.clone(),
    ));
    let view = json!({});
    Arc::new(Shared {
        config: config(dir, runner),
        cwd: dir.to_path_buf(),
        settings: TaskSettings::from_view(Some(&view)),
        discovery: discover(dir, None, None, true),
        without_project: discover(dir, None, None, false),
        project_trust: Mutex::new(fixed_trust(false)),
        view,
        lineage: Lineage::default(),
        available: OnceLock::new(),
        sender: Some(sender),
        steer,
        runtime: Some(runtime),
    })
}

/// F3: a retired instance asking for the manager (as the process-wide workflow scheduler does
/// after a reload) leaves the live session's steer channel, settled batcher, and permission source
/// in place.
#[tokio::test]
async fn a_retired_instance_leaves_the_live_bindings_in_place() {
    const SESSION: &str = "parent";
    let dir = tempfile::tempdir().expect("tmp");
    let (sender, mut started) = mpsc::unbounded_channel();
    let runner: Arc<dyn TaskRunner> = Arc::new(Fake {
        specs: Mutex::default(),
        started: sender,
        release: tokio::sync::Semaphore::new(0),
    });
    let (old_sink, _old_rx) = Sink::new();
    let old = shared_with(
        dir.path(),
        Arc::clone(&runner),
        &old_sink,
        Some(Arc::new(RecordingSteer("old"))),
    );
    old.manager(SESSION);
    let (live_sink, mut delivered) = Sink::new();
    let live = shared_with(
        dir.path(),
        Arc::clone(&runner),
        &live_sink,
        Some(Arc::new(RecordingSteer("live"))),
    );
    let live_manager = live.manager(SESSION);
    old.runtime
        .as_ref()
        .expect("runtime")
        .invalidate("session replaced");
    // The retired instance asks for the manager again; the guard must return before rebinding.
    old.manager(SESSION);
    assert_eq!(
        live_manager
            .steer_channel()
            .and_then(|channel| channel.steer("child", SESSION, "ping")),
        Some(std::path::PathBuf::from("live")),
        "retired instance must not overwrite the live steer channel"
    );
    let request = TaskScope {
        shared: Arc::clone(&live),
        info: Arc::new(CallInfo {
            cwd: dir.path().to_path_buf(),
            session_id: SESSION.to_owned(),
            parent_model: None,
        }),
    }
    .request(
        &json!({"task": "quick", "name": "Quick", "model": "p/m"}),
        None,
    )
    .expect("request");
    live_manager.start(request).expect("started");
    let _id = tokio::time::timeout(LIMIT, started.recv())
        .await
        .expect("a run started")
        .expect("runner alive");
    tokio::time::timeout(LIMIT, delivered.recv())
        .await
        .expect("the result is delivered to the live sink")
        .expect("sink open");
    assert_eq!(lock(&live_sink.sent)[0].0.custom_type, RESULT_MESSAGE_TYPE);
    assert!(lock(&old_sink.sent).is_empty());
}

/// NF-1: a reload builds a second, live instance on the same state root and retires the old
/// runtime; the retired instance asking for the manager must not replace the live instance's
/// source. The live mode differs from the old one, so a clobber by the old keep-last or by an
/// empty source is visible.
#[tokio::test]
async fn a_retired_instance_cannot_clobber_a_different_live_instance() {
    let view = json!({});
    let old = ExtensionRuntime::default();
    old.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    let harness = Harness::with_runtime(view.clone(), old.clone());
    let id = harness.start("first");
    harness.settle(&id).await;
    let live = ExtensionRuntime::default();
    live.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("accept-edits".into()),
    );
    let mut scope = TaskScope::detached(
        harness.scope.shared.config.clone(),
        harness._dir.path().to_path_buf(),
        "S",
        view,
    );
    Arc::get_mut(&mut scope.shared).expect("unshared").runtime = Some(live);
    let manager = scope.manager();
    old.invalidate("reload");
    let _stale = harness.scope.manager();
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    assert_eq!(
        harness.spec_of(&id).permissions.preset.as_deref(),
        Some("accept-edits")
    );
}

/// Once the runtime is retired, a run that starts later still gets the parent's exclusions and
/// mode (the last values read while it was active), not an empty exclusion list.
#[tokio::test]
async fn a_retired_runtime_keeps_the_last_exclusions_and_mode() {
    let excluded = vec!["computer".to_owned(), "computer_*".to_owned()];
    let runtime = ExtensionRuntime::default();
    runtime.bind(Arc::new(Excluding(excluded.clone())));
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("first");
    harness.settle(&id).await;
    let manager = harness.scope.manager();
    runtime.invalidate("session replaced");
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    let spec = harness.spec_of(&id);
    assert_eq!(spec.permissions.preset.as_deref(), Some("read-only"));
    assert_eq!(spec.permissions.exclude_tools, excluded);
}

/// Exclusions of a session bound after the source was registered are read live when a later
/// run starts.
#[tokio::test]
async fn exclusions_bound_after_registration_are_read_live() {
    let runtime = ExtensionRuntime::default();
    let harness = Harness::with_runtime(json!({}), runtime.clone());
    let id = harness.start("first");
    harness.settle(&id).await;
    assert!(harness.spec_of(&id).permissions.exclude_tools.is_empty());
    let manager = harness.scope.manager();
    runtime.bind(Arc::new(Excluding(vec!["computer".into()])));
    manager.resume(&id, Some("more"), true).expect("resumed");
    tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
        .await
        .expect("settled in time");
    assert_eq!(
        harness.spec_of(&id).permissions.exclude_tools,
        vec!["computer".to_owned()]
    );
}

/// GATE-1: execution-gate-blocked models are filtered out of the child's available-models scope
/// as well, failing closed when only gate-blocked models exist under `task.allowedProviders`.
#[tokio::test]
async fn gate_blocked_models_are_excluded_from_child_scope() {
    let dir = tempfile::tempdir().expect("tmp");
    let (sender, mut started) = mpsc::unbounded_channel();
    let fake = Arc::new(Fake {
        specs: Mutex::default(),
        started: sender,
        release: tokio::sync::Semaphore::new(0),
    });
    let mut cfg = config(dir.path(), Arc::clone(&fake) as Arc<dyn TaskRunner>);
    cfg.available_models = Arc::new(|| {
        vec![
            "anthropic/claude-fable-5-2".to_owned(),
            "anthropic/claude-sonnet-4-5".to_owned(),
        ]
    });
    let scope = TaskScope::detached(
        cfg,
        dir.path().to_path_buf(),
        "S-gate",
        json!({"task": {"allowedProviders": ["anthropic"]}}),
    );
    let manager = scope.manager();
    let req = scope
        .request(
            &json!({"task": "work", "name": "Work", "model": "anthropic/claude-sonnet-4-5"}),
            None,
        )
        .expect("request");
    let record = manager.start(req).expect("started");
    let _ = tokio::time::timeout(LIMIT, started.recv())
        .await
        .expect("started in time");
    tokio::time::timeout(LIMIT, manager.wait(&record.id, Some(LIMIT)))
        .await
        .expect("settled in time");
    let spec = lock(&fake.specs).pop().expect("run spec");
    assert_eq!(
        spec.scoped_models,
        Some(vec!["anthropic/claude-sonnet-4-5".to_owned()])
    );

    // When only a gate-blocked model exists under the allowlist, launch fails closed.
    let dir2 = tempfile::tempdir().expect("tmp");
    let (sender2, _started2) = mpsc::unbounded_channel();
    let fake2 = Arc::new(Fake {
        specs: Mutex::default(),
        started: sender2,
        release: tokio::sync::Semaphore::new(0),
    });
    let mut cfg2 = config(dir2.path(), fake2);
    cfg2.available_models = Arc::new(|| vec!["anthropic/claude-fable-5-2".to_owned()]);
    let scope2 = TaskScope::detached(
        cfg2,
        dir2.path().to_path_buf(),
        "S-gate-only",
        json!({"task": {"allowedProviders": ["anthropic"]}}),
    );
    let manager2 = scope2.manager();
    let req2 = scope2
        .request(
            &json!({"task": "work", "name": "Work", "model": "anthropic/claude-sonnet-4-5"}),
            None,
        )
        .expect("request");
    let error = manager2
        .start(req2)
        .expect_err("only gate-blocked model leaves empty child scope");
    let expected = crate::child_model_scope::ChildModelScopeEmptyError {
        allowed_providers: vec!["anthropic".to_owned()],
    };
    assert_eq!(error, expected.to_string());
}
