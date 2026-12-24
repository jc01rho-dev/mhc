//! In-process task children run on their own builtin extensions (omo `createChildResourceLoader`), wake on their
//! own background work and continue open todos (omo#17785). Only the model's answers are scripted.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, FauxProviderHandle, FauxResponseStep, faux_assistant_message,
    faux_provider, faux_tool_call,
};
use maho_ai::types::{AssistantMessage, Context, StopReason, Tool};
use maho_cli::cli::default_extensions::{TASK_CHILD_EXCLUDED_BUILTINS, task_child_factories};
use maho_cli::cli::task_runners::{
    NativeChildModelRegistry, live_parent_tools, native_child_sdk_options, native_child_settings,
    task_child_settings,
};
use maho_core::agent_session::AgentSession;
use maho_core::sdk::{CreateAgentSessionOptions, create_agent_session};
use maho_core::session_manager::SessionManager;
use maho_core::settings_manager::SettingsManager;
use senpi_task::runners::RunnerOutcome;
use senpi_task::runners::in_process::child_handle::{ChildSession, InProcessChildHandle};
use senpi_task::runners::in_process::child_options::{
    ChildResourceLoader, ChildSessionOptions, build_child_session_options,
};
use senpi_task::runners::in_process::runner::ChildSpec;
use senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings;
use senpi_task::runners::in_process::session_manager::ChildSessionManager;

/// Upper bound of one awaited event; no test waits for it to pass.
const BOUND: Duration = Duration::from_secs(60);

type Reply = Arc<dyn Fn(usize, &Context) -> AssistantMessage + Send + Sync>;

struct Machine {
    root: tempfile::TempDir,
    provider: FauxProviderHandle,
    runtime: maho_core::model_runtime::ModelRuntime,
    registry: maho_core::model_registry::ModelRegistry,
    requests: Arc<Mutex<Vec<Context>>>,
}

impl Machine {
    /// Every provider request of the machine is answered by `reply` with its index and its context.
    fn new(reply: Reply) -> Self {
        let root = tempfile::tempdir().expect("root");
        std::fs::create_dir_all(root.path().join("work")).expect("work");
        std::fs::create_dir_all(root.path().join("agent")).expect("agent");
        // An eval cell still running after one second detaches instead of holding its turn for the default minute.
        std::fs::create_dir_all(root.path().join("work/.omo")).expect("project settings");
        std::fs::write(
            root.path().join("work/.omo/codemode.json"),
            r#"{"languages":{"js":true},"cellTimeoutSeconds":1,"foregroundWindowSeconds":1}"#,
        )
        .expect("codemode settings");
        let provider = faux_provider(Default::default()).expect("faux provider");
        let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
            maho_core::model_runtime::CreateModelRuntimeOptions {
                models_path: Some(root.path().join("models.json")),
                providers: Some(Vec::new()),
                ..Default::default()
            },
        )
        .expect("model runtime");
        runtime.register_native_provider(provider.provider.clone());
        let registry = maho_core::model_registry::ModelRegistry::new(runtime.clone());
        registry
            .auth_storage
            .set(
                "faux",
                Some(serde_json::json!({"type":"api_key","key":"child-fixture"})),
            )
            .expect("faux auth");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let steps = (0..12)
            .map(|index| {
                let (reply, requests) = (reply.clone(), requests.clone());
                FauxResponseStep::Factory(Arc::new(move |context, _, _, _| {
                    requests.lock().expect("requests").push(context.clone());
                    let message = reply(index, context);
                    Box::pin(async move { message })
                }))
            })
            .collect();
        provider.set_responses(steps);
        Self {
            root,
            provider,
            runtime,
            registry,
            requests,
        }
    }

    fn cwd(&self) -> String {
        self.root.path().join("work").to_string_lossy().into_owned()
    }

    fn agent_dir(&self) -> String {
        self.root
            .path()
            .join("agent")
            .to_string_lossy()
            .into_owned()
    }

    fn options(&self, tools: Option<Vec<&str>>) -> ChildSessionOptions {
        let children = self.root.path().join("children");
        ChildSessionOptions {
            workpool_identity: None,
            cwd: self.cwd(),
            session_manager: Arc::new(
                ChildSessionManager::create(&self.cwd(), &children.to_string_lossy())
                    .expect("child session manager"),
            ),
            resource_loader: ChildResourceLoader::Minimal,
            system_prompt: None,
            custom_tools: Vec::new(),
            agent_dir: Some(self.agent_dir()),
            auth_storage: Some(self.registry.auth_storage.clone()),
            model_registry: Some(Arc::new(NativeChildModelRegistry(self.registry.clone()))),
            model_runtime: Some(Arc::new(self.runtime.clone())),
            model: Some(Arc::new(
                self.provider.get_model(Some("faux-1")).expect("faux model"),
            )),
            thinking_level: None,
            scoped_models: None,
            settings: Default::default(),
            tools: tools.map(|tools| tools.into_iter().map(str::to_owned).collect()),
            exclude_tools: None,
        }
    }

    /// A parent session with its own builtin extensions, the terminal among them.
    async fn parent(&self, settings: serde_json::Value) -> Arc<AgentSession> {
        let settings = SettingsManager::in_memory(
            settings.as_object().expect("settings object").clone(),
            true,
        );
        let extensions = task_child_factories(Arc::new(OnceLock::new()), &settings, None, false);
        let created = create_agent_session(CreateAgentSessionOptions {
            cwd: Some(self.cwd()),
            agent_dir: Some(self.agent_dir()),
            model: self.provider.get_model(Some("faux-1")),
            model_runtime: Some(self.runtime.clone()),
            session_manager: Some(SessionManager::in_memory(&self.cwd(), None, None)),
            settings_manager: Some(settings),
            extension_factories: extensions,
            ..Default::default()
        })
        .await
        .expect("parent session");
        Arc::new(created.session)
    }

    fn child(
        &self,
        options: ChildSessionOptions,
        parent: Option<&Arc<AgentSession>>,
    ) -> Arc<dyn ChildSession> {
        let parent: Arc<dyn Fn() -> Option<AgentSession> + Send + Sync> = match parent {
            Some(parent) => parent.weak_accessor(),
            None => Arc::new(|| None),
        };
        maho_cli::cli::task_session::factory(tokio::runtime::Handle::current(), parent)(options)
            .expect("native child")
    }

    fn request(&self, index: usize) -> Context {
        self.requests.lock().expect("requests")[index].clone()
    }
}

fn say(text: &str) -> AssistantMessage {
    faux_assistant_message(text, Default::default())
}

fn call(name: &str, arguments: serde_json::Value) -> AssistantMessage {
    faux_assistant_message(
        faux_tool_call(
            name,
            arguments.as_object().expect("arguments").clone(),
            Some(&format!("call-{name}")),
        ),
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
}

/// The tools a request offers. The agent declares them in its system messages, not in `Context::tools`.
fn tools(context: &Context) -> Vec<Tool> {
    maho_ai::types::transcript::get_current_tools(&context.messages)
}

fn tool_names(context: &Context) -> BTreeSet<String> {
    tools(context).into_iter().map(|tool| tool.name).collect()
}

fn tool(context: &Context, name: &str) -> Tool {
    tools(context)
        .into_iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("{name} missing from {:?}", tool_names(context)))
}

/// Runs blocking child work on its own thread, so a hang fails the test instead of the runtime's teardown.
async fn on_thread<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, finished) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    match tokio::time::timeout(BOUND, finished).await {
        Ok(result) => result.unwrap_or_else(|_| panic!("{what} panicked")),
        Err(_) => panic!("{what} did not finish in time"),
    }
}

async fn prompt(child: &Arc<dyn ChildSession>, text: &'static str) {
    let child = Arc::clone(child);
    on_thread("child turn", move || child.prompt(text))
        .await
        .expect("child prompt");
}

async fn dispose(child: Arc<dyn ChildSession>) {
    on_thread("child teardown", move || child.dispose()).await;
}

fn factory_ids(settings: serde_json::Value, bash_sandboxed: bool) -> Vec<String> {
    let settings =
        SettingsManager::in_memory(settings.as_object().expect("settings").clone(), false);
    task_child_factories(Arc::new(OnceLock::new()), &settings, None, bash_sandboxed)
        .into_iter()
        .map(|factory| {
            factory
                .path
                .trim_start_matches("<builtin:")
                .trim_end_matches('>')
                .to_owned()
        })
        .collect()
}

#[test]
fn a_child_loads_the_builtins_and_none_of_the_excluded_ones() {
    let ids = factory_ids(serde_json::json!({}), false);
    for id in [
        "terminal",
        "todowrite",
        "goal",
        "codemode",
        "permission-system",
    ] {
        assert_eq!(
            ids.iter().filter(|candidate| *candidate == id).count(),
            1,
            "{id} in {ids:?}"
        );
    }
    for id in TASK_CHILD_EXCLUDED_BUILTINS
        .iter()
        .chain(&["diff", "files", "tps"])
    {
        assert!(!ids.iter().any(|candidate| candidate == id), "{id}");
    }
}

#[test]
fn a_child_follows_the_callers_builtin_selection_and_keeps_a_sandboxed_bash() {
    let ids = factory_ids(
        serde_json::json!({"disabledBuiltinExtensions":["goal"]}),
        true,
    );
    assert!(!ids.iter().any(|id| id == "goal"));
    assert!(!ids.iter().any(|id| id == "terminal"));
    assert!(ids.iter().any(|id| id == "todowrite"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_childs_background_command_is_its_own_and_its_allow_list_still_limits_it() {
    let machine = Machine::new(Arc::new(|index, _| match index {
        0 => call(
            "bash",
            serde_json::json!({"command":"read released","run_in_background":true}),
        ),
        _ => say("started"),
    }));
    let parent = machine.parent(serde_json::json!({})).await;
    let shared = live_parent_tools(parent.weak_accessor(), tokio::runtime::Handle::current())();
    assert!(shared.iter().any(|tool| tool.name() == "bash"));
    let mut options = machine.options(Some(vec!["bash", "bash_output"]));
    options.custom_tools = shared
        .into_iter()
        .filter(|tool| tool.name() == "bash")
        .collect();
    let child = machine.child(options, Some(&parent));
    prompt(&child, "start the command").await;

    let request = machine.request(0);
    assert_eq!(
        tool_names(&request),
        BTreeSet::from(["bash".to_owned(), "bash_output".to_owned()])
    );
    assert!(tool(&request, "bash").parameters["properties"]["run_in_background"].is_object());
    let work = child
        .pending_async_work()
        .expect("the child owns the command");
    assert_eq!(work.sources[0].source, "terminal-background-sessions");
    assert_eq!(work.sources[0].active_count, 1);
    assert!(parent.active_wake_sources().is_empty());

    dispose(child).await;
    parent.dispose().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_curated_child_keeps_the_read_only_bash_and_gains_no_builtin_tool() {
    let machine = Machine::new(Arc::new(|_, _| say("looked")));
    let base = machine.options(None);
    let spec = ChildSpec {
        cwd: machine.cwd(),
        agent_type: Some("explore".into()),
        agent_dir: base.agent_dir.clone(),
        auth_storage: base.auth_storage.clone(),
        model_registry: base.model_registry.clone(),
        model_runtime: base.model_runtime.clone(),
        model: base.model.clone(),
        ..Default::default()
    };
    let children = machine.root.path().join("curated");
    let options = build_child_session_options(
        &spec,
        ChildSessionManager::create(&machine.cwd(), &children.to_string_lossy())
            .expect("child session manager"),
        &[],
        &[],
        None,
    )
    .expect("child options");
    let child = machine.child(options, None);
    prompt(&child, "look around").await;

    let request = machine.request(0);
    let names = tool_names(&request);
    assert!(tool(&request, "bash").parameters["properties"]["program"].is_object());
    for name in ["eval", "edit", "write", "todo", "monitor", "bash_input"] {
        assert!(!names.contains(name), "{name} in {names:?}");
    }
    dispose(child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_child_settings_copy_the_caller_but_never_its_fallback_policy() {
    let machine = Machine::new(Arc::new(|_, _| say("unused")));
    let parent = machine
        .parent(serde_json::json!({
            "bashEnvPassthrough": ["NPM_TOKEN"],
            "retry": {"modelFallback": true, "fallbackChains": {"faux/faux-1": ["faux/other"]}, "maxRetries": 7}
        }))
        .await;
    let settings = task_child_settings(&RetryFallbackSettings::default(), Some(&parent));
    parent.dispose().await;

    assert_eq!(
        settings.get_bash_env_scrub_passthrough(),
        Some(vec!["NPM_TOKEN".to_owned()])
    );
    let retry = settings.get_value("retry").expect("retry block");
    assert_eq!(retry["modelFallback"], false);
    assert_eq!(retry["fallbackChains"], serde_json::json!({}));
    assert_eq!(retry["maxRetries"], 7);
    // A child whose run ends with its context half full sends no request after its answer (omo#17785).
    assert_eq!(
        settings.get_value("compaction").expect("compaction")["idleCompactionEnabled"],
        false
    );
}

/// The facts and Kibitzer children build their sessions from `native_child_settings` and `minimal_resources`
/// directly (`facts_child.rs`, `kibitzer_child.rs`): neither carries a task child's extensions or settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_built_outside_the_task_child_factory_stay_extension_free() {
    let machine = Machine::new(Arc::new(|_, _| say("unused")));
    let settings = native_child_settings(&RetryFallbackSettings::default());
    assert!(settings.get_global().is_empty());
    assert!(settings.get_value("compaction").is_none());

    let options = native_child_sdk_options(&machine.options(Some(Vec::new())), Vec::new())
        .expect("sdk options");
    assert!(options.minimal_resources);
    assert!(options.child_extension_factories.is_empty());
    let created = create_agent_session(options).await.expect("session");
    assert!(!created.session.extension_runner_bound().await);
    created.session.dispose().await;
}

/// A child starts work with `first_call`, ends its turn with a progress note, and answers `woken: true` once a
/// request carries the text the work printed. The work reads the fifo `go`, which the test writes only after the
/// child's turn has ended.
#[cfg(unix)]
async fn outcome_after_the_work_finishes(
    tool: &str,
    first_call: impl Fn(&str) -> serde_json::Value,
) -> RunnerOutcome {
    let name = tool.to_owned();
    let arguments = Arc::new(OnceLock::<serde_json::Value>::new());
    let first_arguments = Arc::clone(&arguments);
    let machine = Machine::new(Arc::new(move |index, context| match index {
        0 => call(
            &name,
            first_arguments.get().expect("first call arguments").clone(),
        ),
        1 => say("I started it and will report when it finishes"),
        _ => {
            let messages = serde_json::to_string(&context.messages).expect("messages");
            say(&format!(
                "woken: {}",
                messages.contains("released-by-the-test")
            ))
        }
    }));
    let fifo = std::path::Path::new(&machine.cwd()).join("go");
    arguments
        .set(first_call(&fifo.to_string_lossy()))
        .expect("first call arguments set once");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());

    let parent = machine.parent(serde_json::json!({})).await;
    let child = machine.child(machine.options(Some(vec![tool])), Some(&parent));
    let (ended, mut turn_ended) = tokio::sync::mpsc::unbounded_channel();
    let unsubscribe = child.subscribe(Arc::new(move |event| {
        if event["type"] == "agent_end" {
            let _ = ended.send(());
        }
    }));
    let handle = InProcessChildHandle::start("st_wake", child, "start the work");
    tokio::time::timeout(BOUND, turn_ended.recv())
        .await
        .expect("bounded first turn")
        .expect("first turn end");
    // Opening the fifo waits for the work to open its end, so nothing is lost if it is still starting.
    on_thread("release", move || {
        std::fs::write(&fifo, "released-by-the-test\n")
    })
    .await
    .expect("release the work");
    let waiting = Arc::clone(&handle);
    let outcome = on_thread("child outcome", move || waiting.wait_for_idle()).await;
    unsubscribe();
    on_thread("child teardown", move || handle.dispose_handle()).await;
    parent.dispose().await;
    outcome
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_background_command_wakes_the_child_and_its_answer_is_the_outcome() {
    let outcome = outcome_after_the_work_finishes(
        "bash",
        |fifo| serde_json::json!({"command":format!("cat {fifo}"),"run_in_background":true}),
    )
    .await;
    assert_eq!(outcome, RunnerOutcome::completed("woken: true"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_monitor_line_wakes_the_child_and_its_answer_is_the_outcome() {
    let outcome = outcome_after_the_work_finishes(
        "monitor",
        |fifo| serde_json::json!({"description":"the release","command":format!("cat {fifo}")}),
    )
    .await;
    assert_eq!(outcome, RunnerOutcome::completed("woken: true"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_detached_eval_cell_wakes_the_child_and_its_answer_is_the_outcome() {
    let outcome = outcome_after_the_work_finishes("eval", |fifo| {
        serde_json::json!({
            "language": "js",
            "summary": "Wait for the release",
            "code": format!(
                "const {{ promisify }} = await import('node:util'); const {{ execFile }} = await import('node:child_process'); (await promisify(execFile)('cat', ['{fifo}'])).stdout"
            ),
            "on_timeout": "detach"
        })
    })
    .await;
    assert_eq!(outcome, RunnerOutcome::completed("woken: true"));
}

fn open_one_task() -> AssistantMessage {
    call(
        "todo",
        serde_json::json!({"op":"init","list":[{"phase":"Work","items":["Fix the parser"]}]}),
    )
}

async fn outcome_of(machine: &Machine, prompt: &str) -> RunnerOutcome {
    let child = machine.child(machine.options(Some(vec!["todo"])), None);
    let handle = InProcessChildHandle::start("st_todo", child, prompt);
    let waiting = Arc::clone(&handle);
    let outcome = on_thread("child outcome", move || waiting.wait_for_idle()).await;
    on_thread("child teardown", move || handle.dispose_handle()).await;
    outcome
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_todo_continues_the_child_twice_and_its_last_answer_is_the_outcome() {
    let machine = Machine::new(Arc::new(|index, _| match index {
        0 => open_one_task(),
        1 => say("first answer"),
        2 => say("second answer"),
        3 => say("third answer"),
        _ => say("an answer nobody asked for"),
    }));
    let outcome = outcome_of(&machine, "fix it").await;

    assert_eq!(outcome, RunnerOutcome::completed("third answer"));
    let requests = machine.requests.lock().expect("requests");
    assert_eq!(requests.len(), 4);
    // The child still opens like a one-shot run: nothing forces a plan before its first answer.
    let opening = serde_json::to_string(&requests[0].messages).expect("messages");
    let reminder = serde_json::to_string(maho_ext_todotools::first_turn::FIRST_TURN_REMINDER)
        .expect("reminder");
    assert!(!opening.contains(reminder.trim_matches('"')));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_closed_its_todo_is_not_continued() {
    let machine = Machine::new(Arc::new(|index, _| match index {
        0 => open_one_task(),
        1 => call(
            "todo",
            serde_json::json!({"op":"done","task":"Fix the parser"}),
        ),
        2 => say("all done"),
        _ => say("an answer nobody asked for"),
    }));
    let outcome = outcome_of(&machine, "fix it").await;

    assert_eq!(outcome, RunnerOutcome::completed("all done"));
    assert_eq!(machine.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_child_is_not_continued_past_the_turn_in_flight() {
    let stopping = Arc::new(OnceLock::<Arc<dyn ChildSession>>::new());
    let stopped = Arc::clone(&stopping);
    let machine = Machine::new(Arc::new(move |index, _| match index {
        0 => open_one_task(),
        1 => {
            // What the manager does to a child it cancels without aborting its running turn.
            stopped.get().expect("child").clear_queued_input();
            say("the last answer")
        }
        _ => say("an answer nobody asked for"),
    }));
    let child = machine.child(machine.options(Some(vec!["todo"])), None);
    assert!(stopping.set(Arc::clone(&child)).is_ok());
    prompt(&child, "fix it").await;

    assert_eq!(
        child.get_last_assistant_text().as_deref(),
        Some("the last answer")
    );
    assert_eq!(machine.requests.lock().expect("requests").len(), 2);
    dispose(child).await;
}
