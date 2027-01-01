//! Port of senpi `issue-3140-restored-keepalive.test.ts`: a restored session with recent cached
//! history does not arm the idle keep-alive until the person shows activity, for every
//! `session_start` reason. The extension runs behind a real `ExtensionRunner`, so activity
//! reaches it through the host's `on_user_activity` wiring.
use maho_ext_api::*;
use maho_ext_cache_keepalive::CacheKeepalive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const SAFE_WAIT_SECONDS: f64 = 300.0;

struct Host {
    model: Model,
    entries: Mutex<Vec<SessionEntry>>,
    /// `promptCache.keepAlive.enabled`, read live like the settings manager.
    keep_alive: AtomicBool,
    /// Whole-history reads (`get_entries`), the slow transcript read.
    entry_reads: AtomicUsize,
    /// Live context reads (`get_context_agent_messages`), the fast transcript read.
    context_reads: AtomicUsize,
    /// Whether `get_context_agent_messages` returns the hydrated context (`false` exercises the
    /// `build_context_messages` fallback path).
    use_live_context: bool,
    /// Error notifications; `None` makes any notification fail the test.
    notices: Mutex<Option<Vec<String>>>,
    activity: Arc<Mutex<Vec<(u64, UserActivityListener)>>>,
    next_listener: std::sync::atomic::AtomicU64,
    builds: std::sync::atomic::AtomicU64,
}
impl Host {
    fn new(keep_alive: bool) -> Arc<Self> {
        Self::with_live_context(keep_alive, true)
    }
    fn without_live_context(keep_alive: bool) -> Arc<Self> {
        Self::with_live_context(keep_alive, false)
    }
    fn with_live_context(keep_alive: bool, use_live_context: bool) -> Arc<Self> {
        let model = model();
        Arc::new(Self {
            entries: Mutex::new(restored_entries(&model)),
            model,
            keep_alive: keep_alive.into(),
            entry_reads: AtomicUsize::new(0),
            context_reads: AtomicUsize::new(0),
            use_live_context,
            notices: Mutex::new(None),
            activity: Arc::default(),
            next_listener: Default::default(),
            builds: Default::default(),
        })
    }
    fn push(&self, entry: SessionEntry) {
        self.entries.lock().expect("entries").push(entry);
    }
    /// Transcript reads of either path the host offers: the live context and the entries.
    fn reads(&self) -> usize {
        self.context_reads.load(Ordering::SeqCst) + self.entry_reads.load(Ordering::SeqCst)
    }
    fn notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .expect("notices")
            .clone()
            .expect("notices recorded")
    }
    fn record_user_activity(&self, kind: UserActivityKind) {
        let listeners: Vec<_> = self
            .activity
            .lock()
            .expect("activity listeners")
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(kind);
        }
    }
}
impl ToolSessionManager for Host {
    fn session_id(&self) -> &str {
        "restored"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for Host {
    fn get_entries(&self) -> Vec<SessionEntry> {
        self.entry_reads.fetch_add(1, Ordering::SeqCst);
        self.entries.lock().expect("entries").clone()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        self.entries.lock().expect("entries").clone()
    }
    /// The host's hydrated context at the current leaf; `None` (fall back to `build_context_messages`
    /// / entries) when disabled or when a message does not decode, like a host without a hydrated view.
    fn get_context_agent_messages(&self) -> Option<Vec<AgentMessage>> {
        if !self.use_live_context {
            return None;
        }
        self.context_reads.fetch_add(1, Ordering::SeqCst);
        let entries = self.entries.lock().expect("entries");
        let data = entries
            .iter()
            .map(|entry| entry.data.clone())
            .collect::<Vec<_>>();
        let leaf = entries.last().map(|entry| entry.id.as_str());
        maho_core::session_manager::build_session_context(&data, leaf)
            .messages
            .into_iter()
            .map(|message| serde_json::from_value(message).ok())
            .collect()
    }
    fn get_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> (usize, Vec<SessionEntry>) {
        let entries = self.entries.lock().expect("entries");
        let len = entries.len();
        let mut tail = Vec::new();
        let mut done = false;
        for entry in entries.iter().rev() {
            if tail.len() >= min_entries && done {
                break;
            }
            done = satisfied(&entry.data);
            tail.push(entry.clone());
        }
        tail.reverse();
        (len, tail)
    }
    fn get_leaf_id(&self) -> Option<String> {
        self.entries
            .lock()
            .expect("entries")
            .last()
            .map(|entry| entry.id.clone())
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
    /// Counts every context the extension asks for, so a test can tell a session start that kept
    /// the built context from one that only read the last usage out of it. Answering `None` keeps
    /// the host on its plain `build_session_context(&entries)` projection.
    fn build_context_messages(&self) -> Option<Vec<JsonValue>> {
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        None
    }
}
impl ExtensionActions for Host {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err("unexpected message".into())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err("unexpected user message".into())
    }
    fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
}
impl ExtensionContextActions for Host {
    fn get_model(&self) -> Option<Model> {
        Some(self.model.clone())
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        None
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        Vec::new()
    }
    fn get_agent_dir(&self) -> PathBuf {
        "/fixture/agent".into()
    }
    fn is_idle(&self) -> bool {
        true
    }
    fn is_project_trusted(&self) -> bool {
        true
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        None
    }
    fn abort(&self, _: Option<AbortSource>) {}
    fn has_pending_messages(&self) -> bool {
        false
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Err("unexpected reload".into()) })
    }
    fn is_compacting(&self) -> bool {
        false
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        Box::pin(async { Ok(Default::default()) })
    }
    fn shutdown(&self) {}
    fn get_context_usage(&self) -> Option<ContextUsage> {
        None
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        panic!("unexpected compaction settings")
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        Some(SAFE_WAIT_SECONDS)
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
        None
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        PromptCacheKeepAliveSettings {
            enabled: self.keep_alive.load(Ordering::SeqCst),
            max_requests_per_session: 1,
            max_cost_usd_per_session: 0.05,
            margin_seconds: 0.0,
        }
    }
    fn on_user_activity(&self, listener: UserActivityListener) -> Option<UserActivityUnsubscribe> {
        let id = self
            .next_listener
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.activity
            .lock()
            .expect("activity listeners")
            .push((id, listener));
        let activity = Arc::clone(&self.activity);
        Some(Box::new(move || {
            activity
                .lock()
                .expect("activity listeners")
                .retain(|(existing, _)| *existing != id)
        }))
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        panic!("unexpected settings")
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        panic!("unexpected settings")
    }
    fn get_image_settings(&self) -> ImageSettings {
        panic!("unexpected settings")
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        panic!("unexpected settings")
    }
    fn compact(&self, _: CompactOptions) {
        panic!("unexpected compaction")
    }
    fn prepare_provider_request(
        &self,
        _: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        Box::pin(async { Err("unexpected provider request".into()) })
    }
    fn begin_compaction(&self, _: BeginCompactionOptions) -> Option<AbortSignal> {
        panic!("unexpected compaction")
    }
    fn update_compaction(&self, _: UpdateCompactionOptions) {
        panic!("unexpected compaction")
    }
    fn end_compaction(&self, _: EndCompactionOptions) {
        panic!("unexpected compaction")
    }
    fn get_message_revision(&self) -> u64 {
        0
    }
    fn apply_compaction(
        &self,
        _: CompactionResult,
        _: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        Box::pin(async { Err("unexpected compaction".into()) })
    }
    fn get_system_prompt(&self) -> String {
        String::new()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        Default::default()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        panic!("unexpected hooks")
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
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
        true
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}
struct Ui(Arc<Host>);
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
    fn notify(&self, message: &str, _: NotificationType) {
        self.0
            .notices
            .lock()
            .expect("notices")
            .as_mut()
            .unwrap_or_else(|| panic!("unexpected notification: {message}"))
            .push(message.into());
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
        Box::pin(async { Err("headless fixture".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn model() -> Model {
    serde_json::from_value(serde_json::json!({"id":"restored","name":"restored","api":"anthropic-messages","provider":"anthropic","baseUrl":"https://api.anthropic.com","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":200000,"maxTokens":8192}))
        .expect("anthropic model fixture")
}

/// One cached assistant turn whose safe wait has already elapsed, so an armed keep-alive would
/// fire without delay (upstream advances fake timers past the wait).
fn restored_entries(model: &Model) -> Vec<SessionEntry> {
    let completed_at = maho_ai::utils::diagnostics::now_ms() - (SAFE_WAIT_SECONDS as i64) * 1000;
    vec![assistant_entry(model, "cached", None, completed_at)]
}

fn assistant_entry(
    model: &Model,
    id: &str,
    parent: Option<&str>,
    completed_at: i64,
) -> SessionEntry {
    let mut assistant = maho_ai::providers::faux::faux_assistant_message(
        "cached response",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            timestamp: Some(completed_at),
            ..Default::default()
        },
    );
    assistant.api = model.api.clone();
    assistant.provider = model.provider.clone();
    assistant.model = model.id.clone();
    assistant.usage.cache_read = 45_000;
    let message = serde_json::to_value(&assistant).expect("assistant message");
    let data = serde_json::json!({"type":"message","id":id,"parentId":parent,"timestamp":"2026-10-31T00:00:00.000Z","message":message});
    SessionEntry {
        id: id.into(),
        parent_id: parent.map(str::to_owned),
        timestamp: "2026-10-31T00:00:00.000Z".into(),
        kind: "message".into(),
        data,
    }
}

/// A `custom` entry: extension state that never reaches the LLM context.
fn custom_entry(id: &str, parent: &str) -> SessionEntry {
    SessionEntry {
        id: id.into(),
        parent_id: Some(parent.into()),
        timestamp: "2026-10-31T00:00:01.000Z".into(),
        kind: "custom".into(),
        data: serde_json::json!({"type":"custom","id":id,"parentId":parent,"timestamp":"2026-10-31T00:00:01.000Z","customType":"other","data":{}}),
    }
}

/// A message entry whose message reaches the context but does not decode as an `AgentMessage`.
fn undecodable_entry(id: &str, parent: &str) -> SessionEntry {
    SessionEntry {
        id: id.into(),
        parent_id: Some(parent.into()),
        timestamp: "2026-10-31T00:00:02.000Z".into(),
        kind: "message".into(),
        data: serde_json::json!({"type":"message","id":id,"parentId":parent,"timestamp":"2026-10-31T00:00:02.000Z","message":{"role":"undecodable"}}),
    }
}

fn context(host: &Arc<Host>) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui(host.clone())),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: "/fixture".into(),
        agent_dir: "/fixture/agent".into(),
        session_manager: host.clone(),
        model_registry: Arc::new(Registry),
        model: Some(host.model.clone()),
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

#[tokio::test(start_paused = true)]
async fn restored_keepalive_waits_for_first_activity_after_every_session_start_reason() {
    for reason in [
        SessionReason::Startup,
        SessionReason::Resume,
        SessionReason::Fork,
        SessionReason::Reload,
    ] {
        let host = Host::new(true);
        let (warmed, mut warms) = tokio::sync::mpsc::unbounded_channel();
        let keepalive = CacheKeepalive {
            warm: Arc::new(move |_, messages, _, _| {
                let warmed = warmed.clone();
                Box::pin(async move {
                    let _receiver_alive = warmed.send(messages.len());
                    Ok::<_, ExtensionFailure>(
                        maho_ai::api::warm_prompt_cache::WarmPromptCacheResult::Unsupported,
                    )
                })
            }),
            prewarm: Arc::new(|_, _, _| {
                Box::pin(async { panic!("anthropic sessions are not prewarmed") })
            }),
        };
        let mut runner =
            maho_ext_host::ExtensionRunner::from_static(vec![Box::new(keepalive)], context(&host));
        runner.bind_core(host.clone(), context(&host));
        runner
            .bind_context_actions(host.clone())
            .expect("bind context actions");
        let start = |reason| {
            ExtensionEvent::SessionStart(SessionStartEvent {
                sizes_only: false,
                reason,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            })
        };
        runner
            .emit(start(SessionReason::Startup))
            .await
            .expect("startup");
        if reason != SessionReason::Startup {
            runner.emit(start(reason)).await.expect("restart");
        }
        assert!(runner.errors.is_empty(), "{:?}", runner.errors);

        // Paused time advances only once every spawned task is idle, so an armed ping would run.
        tokio::time::sleep(std::time::Duration::from_secs(SAFE_WAIT_SECONDS as u64)).await;
        assert!(
            warms.try_recv().is_err(),
            "{reason:?}: restored history armed the keep-alive"
        );

        host.record_user_activity(UserActivityKind::Draft);
        let restored = tokio::time::timeout(std::time::Duration::from_secs(5), warms.recv())
            .await
            .expect("activity arms the keep-alive")
            .expect("warm request");
        assert_eq!(restored, 1, "{reason:?}");
        tokio::time::sleep(std::time::Duration::from_secs(SAFE_WAIT_SECONDS as u64)).await;
        // The fake provider reports the model unsupported, which stops the keep-alive.
        assert!(
            warms.try_recv().is_err(),
            "{reason:?}: one warm per activity"
        );
    }
}

/// senpi#8528: `session_start` reads the last assistant usage and timestamp from the built context
/// and keeps nothing else, so a reopened session that runs no turn does not hold its transcript
/// twice; a ping that fires first builds the context when it fires.
#[tokio::test(start_paused = true)]
async fn a_ping_before_any_turn_builds_the_context_instead_of_reusing_a_session_start_copy() {
    let host = Host::without_live_context(true);
    let (warmed, mut warms) = tokio::sync::mpsc::unbounded_channel();
    let keepalive = CacheKeepalive {
        warm: Arc::new(move |_, messages, _, _| {
            let warmed = warmed.clone();
            Box::pin(async move {
                let _receiver_alive = warmed.send(messages.len());
                Ok::<_, ExtensionFailure>(
                    maho_ai::api::warm_prompt_cache::WarmPromptCacheResult::Unsupported,
                )
            })
        }),
        prewarm: Arc::new(|_, _, _| {
            Box::pin(async { panic!("anthropic sessions are not prewarmed") })
        }),
    };
    let mut runner =
        maho_ext_host::ExtensionRunner::from_static(vec![Box::new(keepalive)], context(&host));
    runner.bind_core(host.clone(), context(&host));
    runner
        .bind_context_actions(host.clone())
        .expect("bind context actions");
    runner
        .emit(ExtensionEvent::SessionStart(SessionStartEvent {
            sizes_only: false,
            reason: SessionReason::Resume,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        }))
        .await
        .expect("session start");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    // The usage and timestamp still come from the built context: without them nothing would arm.
    assert_eq!(host.builds.load(std::sync::atomic::Ordering::SeqCst), 1);

    host.record_user_activity(UserActivityKind::Draft);
    let sent = tokio::time::timeout(std::time::Duration::from_secs(5), warms.recv())
        .await
        .expect("activity arms the keep-alive")
        .expect("warm request");
    // The ping built the context itself instead of a session-start copy being kept for it.
    assert_eq!(sent, 1);
    assert_eq!(host.builds.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// index.ts `if (event.sizesOnly) return;`: a sizes-only `session_start` neither starts the
/// session prewarm nor arms the keep-alive, so nothing subscribes to user activity and activity
/// cannot trigger a warm. A normal start on the same runner then subscribes, proving the probe.
#[tokio::test]
async fn sizes_only_session_start_neither_prewarms_nor_arms() {
    let host = Host::new(true);
    let (warmed, mut warms) = tokio::sync::mpsc::unbounded_channel();
    let keepalive = CacheKeepalive {
        warm: Arc::new(move |_, messages, _, _| {
            let warmed = warmed.clone();
            Box::pin(async move {
                let _receiver_alive = warmed.send(messages.len());
                Ok::<_, ExtensionFailure>(
                    maho_ai::api::warm_prompt_cache::WarmPromptCacheResult::Unsupported,
                )
            })
        }),
        prewarm: Arc::new(|_, _, _| Box::pin(async { panic!("sizes-only startup prewarmed") })),
    };
    let mut runner =
        maho_ext_host::ExtensionRunner::from_static(vec![Box::new(keepalive)], context(&host));
    runner.bind_core(host.clone(), context(&host));
    runner
        .bind_context_actions(host.clone())
        .expect("bind context actions");
    let start = |sizes_only| {
        ExtensionEvent::SessionStart(SessionStartEvent {
            sizes_only,
            reason: SessionReason::Startup,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        })
    };
    runner.emit(start(true)).await.expect("sizes-only startup");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    assert!(
        host.activity.lock().expect("activity listeners").is_empty(),
        "sizes-only startup subscribed the prewarm or the startup gate"
    );
    host.record_user_activity(UserActivityKind::Draft);
    assert!(
        warms.try_recv().is_err(),
        "sizes-only startup armed the keep-alive"
    );

    runner.emit(start(false)).await.expect("startup");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    assert!(
        !host.activity.lock().expect("activity listeners").is_empty(),
        "a normal startup subscribes to user activity"
    );
}

type Warms = tokio::sync::mpsc::UnboundedReceiver<usize>;

/// A keep-alive behind a real runner whose warm reports how many messages it was given.
fn keepalive_runner(host: &Arc<Host>) -> (maho_ext_host::ExtensionRunner, Warms) {
    let (warmed, warms) = tokio::sync::mpsc::unbounded_channel();
    let keepalive = CacheKeepalive {
        warm: Arc::new(move |_, messages, _, _| {
            let warmed = warmed.clone();
            Box::pin(async move {
                let _receiver_alive = warmed.send(messages.len());
                Ok::<_, ExtensionFailure>(
                    maho_ai::api::warm_prompt_cache::WarmPromptCacheResult::Unsupported,
                )
            })
        }),
        prewarm: Arc::new(|_, _, _| {
            Box::pin(async { panic!("anthropic sessions are not prewarmed") })
        }),
    };
    let mut runner =
        maho_ext_host::ExtensionRunner::from_static(vec![Box::new(keepalive)], context(host));
    runner.bind_core(host.clone(), context(host));
    runner
        .bind_context_actions(host.clone())
        .expect("bind context actions");
    (runner, warms)
}

fn session_start() -> ExtensionEvent {
    ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::Resume,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    })
}

/// With the keep-alive off (the default) `session_start` does not read the transcript, and
/// activity does not reach it either; with it on, the read stays at `session_start`.
#[tokio::test]
async fn session_start_reads_the_transcript_only_with_the_keepalive_on() {
    for keep_alive in [false, true] {
        let host = Host::new(keep_alive);
        let (mut runner, mut warms) = keepalive_runner(&host);
        runner.emit(session_start()).await.expect("session start");
        assert!(runner.errors.is_empty(), "{:?}", runner.errors);
        // An enabled start reads the transcript once, whichever path the runner between the
        // extension and this host forwards to.
        let expected = if keep_alive { 1 } else { 0 };
        assert_eq!(host.reads(), expected, "keep-alive {keep_alive}");
        if !keep_alive {
            host.record_user_activity(UserActivityKind::Draft);
            assert!(warms.try_recv().is_err(), "a disabled keep-alive warmed");
            assert_eq!(host.reads(), 0);
        }
    }
}

/// Turning the keep-alive on after a disabled `session_start` restores `usage` and `last` from
/// the remembered `session_start` leaf (whose elapsed wait fires the ping at once, even when a
/// later assistant message was appended with a fresh timestamp) and holds no copy of the
/// transcript (senpi#8528): the ping builds the current context when it fires.
#[tokio::test]
async fn keepalive_enabled_mid_session_warms_with_the_session_start_messages() {
    for later_message in [false, true] {
        let host = Host::new(false);
        let (mut runner, mut warms) = keepalive_runner(&host);
        runner.emit(session_start()).await.expect("session start");
        assert!(runner.errors.is_empty(), "{:?}", runner.errors);
        assert_eq!(host.reads(), 0);

        host.push(custom_entry("note", "cached"));
        if later_message {
            host.push(assistant_entry(
                &host.model,
                "later",
                Some("note"),
                maho_ai::utils::diagnostics::now_ms(),
            ));
        }
        host.keep_alive.store(true, Ordering::SeqCst);
        host.record_user_activity(UserActivityKind::Draft);
        let warmed = tokio::time::timeout(std::time::Duration::from_secs(5), warms.recv())
            .await
            .expect("activity arms the enabled keep-alive at the restored timestamp")
            .expect("warm request");
        let expected_warmed = if later_message { 2 } else { 1 };
        assert_eq!(warmed, expected_warmed, "later message {later_message}");
        // One read to resolve the pending restore at the remembered leaf (live context when only
        // custom entries were appended, entry rebuild otherwise) plus one ping-time context build.
        let expected_reads = if later_message { (1, 1) } else { (2, 0) };
        assert_eq!(
            (
                host.context_reads.load(Ordering::SeqCst),
                host.entry_reads.load(Ordering::SeqCst),
            ),
            expected_reads,
            "later message {later_message}"
        );
        assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    }
}

/// A pending restore whose transcript does not decode fails once and is dropped: the next arm
/// (here a resumed session) neither reads the transcript again nor reports the error again.
#[tokio::test]
async fn failed_pending_restore_is_not_read_again() {
    let host = Host::new(false);
    host.push(undecodable_entry("broken", "cached"));
    *host.notices.lock().expect("notices") = Some(Vec::new());
    let (mut runner, mut warms) = keepalive_runner(&host);
    runner.emit(session_start()).await.expect("session start");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);

    host.keep_alive.store(true, Ordering::SeqCst);
    host.record_user_activity(UserActivityKind::Draft);
    assert_eq!(host.notices().len(), 1, "the failed read is reported");
    // The transcript does not decode, so the restore read fails once.
    let reads = host.reads();
    assert!(reads > 0, "the failed restore read nothing");

    runner
        .emit(ExtensionEvent::SessionResumed)
        .await
        .expect("session resumed");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    assert_eq!(host.reads(), reads, "the dropped restore was read again");
    assert_eq!(host.notices().len(), 1);
    assert!(warms.try_recv().is_err(), "an unrestored session warmed");
}

/// A later `session_start` replaces the pending restore of the one before, also when its own
/// eager read fails: activity then neither warms nor reads the earlier leaf.
#[tokio::test]
async fn later_session_start_drops_the_earlier_pending_restore() {
    for decodable in [true, false] {
        let host = Host::new(false);
        let (mut runner, mut warms) = keepalive_runner(&host);
        runner.emit(session_start()).await.expect("first start");
        assert!(runner.errors.is_empty(), "{:?}", runner.errors);

        // The next session holds two cached turns; enabled, its start reads them at once.
        let completed_at =
            maho_ai::utils::diagnostics::now_ms() - (SAFE_WAIT_SECONDS as i64) * 1000;
        let mut next = vec![
            assistant_entry(&host.model, "first", None, completed_at),
            assistant_entry(&host.model, "second", Some("first"), completed_at),
        ];
        if !decodable {
            next.push(undecodable_entry("broken", "second"));
        }
        *host.entries.lock().expect("entries") = next;
        host.keep_alive.store(true, Ordering::SeqCst);
        runner.emit(session_start()).await.expect("second start");
        assert_eq!(runner.errors.is_empty(), decodable, "{:?}", runner.errors);
        let reads = host.reads();

        host.record_user_activity(UserActivityKind::Draft);
        if decodable {
            let warmed = tokio::time::timeout(std::time::Duration::from_secs(5), warms.recv())
                .await
                .expect("activity arms the keep-alive")
                .expect("warm request");
            assert_eq!(warmed, 2, "warmed with the earlier session's restore");
        } else {
            assert!(warms.try_recv().is_err(), "warmed without a restore");
        }
        // senpi#8528: an armed ping builds the current context once; a failed start reads nothing more.
        let expected_reads = if decodable { reads + 1 } else { reads };
        assert_eq!(host.reads(), expected_reads, "decodable {decodable}");
    }
}

/// A completed turn replaces a pending restore: once enabled, the keep-alive warms with the turn's
/// messages, not the `session_start` ones, and never reads the transcript.
#[tokio::test(start_paused = true)]
async fn completed_turn_replaces_the_pending_restore() {
    let host = Host::new(false);
    let (mut runner, mut warms) = keepalive_runner(&host);
    runner.emit(session_start()).await.expect("session start");
    let now = maho_ai::utils::diagnostics::now_ms();
    let message = |id: &str, parent: Option<&str>| {
        let entry = assistant_entry(&host.model, id, parent, now);
        serde_json::from_value::<AgentMessage>(entry.data["message"].clone())
            .expect("agent message")
    };
    let messages = vec![message("first", None), message("second", Some("first"))];
    runner
        .emit(ExtensionEvent::AgentEnd {
            messages,
            aborted: None,
            will_retry: None,
            abort_source: None,
        })
        .await
        .expect("agent end");
    host.keep_alive.store(true, Ordering::SeqCst);
    runner
        .emit(ExtensionEvent::AgentSettled {
            fallback_exhausted: None,
        })
        .await
        .expect("agent settled");
    assert!(runner.errors.is_empty(), "{:?}", runner.errors);
    // The turn completed now, so the ping waits out the safe wait on the paused clock.
    let warmed = tokio::time::timeout(
        std::time::Duration::from_secs(2 * SAFE_WAIT_SECONDS as u64),
        warms.recv(),
    )
    .await
    .expect("the settled turn arms the keep-alive")
    .expect("warm request");
    assert_eq!(warmed, 2);
    assert_eq!(host.reads(), 0);
}
