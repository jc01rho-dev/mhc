//! Port of `packages/omo-senpi/src/components/task/delegated-provider-gate.test.ts` and
//! `packages/omo-senpi/src/components/task/index.test.ts` wiring assertions (`omo#10378`, `#16403`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use maho_ext_api::*;
use maho_omo_task::{
    component::TaskComponent,
    delegated_provider_gate::{
        register_delegated_provider_gate, register_delegated_provider_gate_with_env,
        register_delegated_provider_gate_with_probe,
    },
    engine::{ComposeTaskEngineDeps, compose_task_engine},
    process_sweep::SessionStartProcessSweepOptions,
};
use senpi_task::{
    DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR, PROVIDER_REQUEST_REFUSED_ERROR,
    manager::types::{ManagedRunner, ManagedRunnerResult, ManagedRunners, ManagedStartSpec},
    store::StateDirConfig,
    team::{liveness_ownership::TeamMemberOwnershipDeps, runtime_config::TeamTaskBounds},
};
use serde_json::{Value, json};

use crate::support;

struct SpawnedChildSession;

impl ToolSessionManager for SpawnedChildSession {
    fn session_id(&self) -> &str {
        "child-session"
    }

    fn session_file(&self) -> Option<&Path> {
        None
    }
}

impl SessionManager for SpawnedChildSession {
    fn is_spawned_child(&self) -> bool {
        true
    }

    fn get_entries(&self) -> Vec<SessionEntry> {
        vec![]
    }

    fn get_branch(&self) -> Vec<SessionEntry> {
        vec![]
    }

    fn get_leaf_id(&self) -> Option<String> {
        None
    }

    fn get_session_name(&self) -> Option<String> {
        None
    }
}

struct NeverStarts;

impl ManagedRunner for NeverStarts {
    fn start(&self, _: &ManagedStartSpec) -> ManagedRunnerResult {
        panic!("wiring test must not start children")
    }
}

#[derive(Default)]
struct NoopActions;

impl ExtensionActions for NoopActions {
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

    fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        Ok(())
    }

    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(vec![])
    }
}

fn model(provider: &str, id: &str) -> Model {
    Model {
        id: id.into(),
        name: id.into(),
        api: "openai-completions".into(),
        provider: provider.into(),
        base_url: "https://example.test".into(),
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        supports_assistant_prefill: None,
        input: vec![],
        cost: Default::default(),
        context_window: 1000,
        max_tokens: 100,
        sampling_params: None,
        headers: None,
        cache_retention: None,
        upstream_model_id: None,
        service_tier: None,
        recover_text_tool_calls: None,
        compat: None,
        default_thinking_level: None,
        input_limits: None,
        deprecated: None,
        release_date: None,
    }
}

fn child_context() -> ExtensionContext {
    let mut ctx = support::context();
    ctx.session_manager = Arc::new(SpawnedChildSession);
    ctx
}

async fn request_outcome(
    api: &ExtensionApi,
    request_model: Option<Model>,
    ctx: &ExtensionContext,
) -> String {
    let mut event = ExtensionEvent::BeforeProviderRequest {
        payload: json!({}),
        model: request_model,
        headers: None,
    };
    let Some(handlers) = api
        .registered
        .handlers
        .get(&EventKind::BeforeProviderRequest)
    else {
        return "sent".to_string();
    };
    for handler in handlers {
        if let Err(error) = handler(&mut event, ctx).await {
            let name = error.class.as_deref().unwrap_or("Error");
            return format!("{name}: {}", error.message);
        }
    }
    "sent".to_string()
}

fn build_engine(cwd: &Path, config: Value) -> maho_omo_task::engine::TaskEngine {
    let runner = Arc::new(NeverStarts);
    compose_task_engine(ComposeTaskEngineDeps {
        cwd: cwd.to_path_buf(),
        config,
        runners: ManagedRunners {
            in_process: runner.clone(),
            process: runner,
        },
        actions: Arc::new(NoopActions),
        coordinator: None,
        resolve_registry: support::fake_resolve_registry(),
        host_transport: None,
    })
}

fn ownership(cwd: &Path) -> TeamMemberOwnershipDeps {
    TeamMemberOwnershipDeps {
        state_dir: StateDirConfig {
            project_dir: cwd.to_path_buf(),
            task_state_dir: None,
        },
        team_bounds: TeamTaskBounds {
            max_members: 4,
            max_parallel_members: 2,
            max_wall_clock_minutes: 10,
        },
        load_runtime_state: None,
    }
}

fn noop_sweep() -> SessionStartProcessSweepOptions {
    SessionStartProcessSweepOptions {
        env: BTreeMap::new(),
        sweep: Arc::new(|| Ok(())),
        info: Arc::new(|_| {}),
        warn: Arc::new(|_| {}),
    }
}

#[tokio::test]
async fn given_a_spawned_child_when_the_allowlist_narrows_between_two_requests_then_the_next_request_is_refused()
 {
    let allowed = Arc::new(Mutex::new(vec![
        "opencodex".to_string(),
        "opengateway".to_string(),
    ]));
    let reader = Arc::clone(&allowed);
    let mut api = support::api();
    register_delegated_provider_gate_with_env(
        &mut api,
        Arc::new(
            move || json!({ "task": { "allowedProviders": reader.lock().expect("allowed").clone() } }),
        ),
        None,
        &BTreeMap::new(),
    );
    let child = child_context();
    let root = support::context();
    let unlisted = model("opengateway", "glm-5.3");
    let listed = model("opencodex", "glm-5.3");

    assert_eq!(
        request_outcome(&api, Some(unlisted.clone()), &child).await,
        "sent"
    );

    *allowed.lock().expect("allowed") = vec!["opencodex".to_string()];
    let refused = request_outcome(&api, Some(unlisted.clone()), &child).await;

    assert!(
        refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{refused}"
    );
    assert!(refused.contains("task.allowedProviders"), "{refused}");
    assert_eq!(request_outcome(&api, Some(listed), &child).await, "sent");
    assert_eq!(request_outcome(&api, Some(unlisted), &root).await, "sent");
}

#[tokio::test]
async fn given_a_dag_child_session_which_skips_the_task_engine_when_its_provider_request_goes_out_then_the_task_components_gate_still_refuses_it()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let engine = build_engine(
        root.path(),
        json!({ "task": { "allowedProviders": ["opencodex"] } }),
    );
    let mut api = support::api();
    api.profile
        .session_context
        .insert("role".to_string(), "dag_child".to_string());
    api.profile
        .session_context
        .insert("task_id".to_string(), "st_1".to_string());

    let component = TaskComponent::register(
        &mut api,
        engine,
        Default::default(),
        ownership(root.path()),
        false,
    )
    .expect("register");

    assert!(component.is_none());
    assert!(api.registered.tools.is_empty());
    assert_eq!(
        api.registered
            .handlers
            .keys()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            EventKind::BeforeProviderRequest,
            EventKind::SessionBeforeCompact,
        ])
    );
    let child = child_context();
    let refused = request_outcome(&api, Some(model("opengateway", "glm-5.3")), &child).await;
    assert!(
        refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{refused}"
    );
    assert_eq!(
        request_outcome(&api, Some(model("opencodex", "glm-5.3")), &child).await,
        "sent"
    );
}

#[tokio::test]
async fn task_component_wiring_registers_allowlist_gate_for_member_disabled_and_full_boot() {
    let root = tempfile::tempdir().expect("tempdir");

    let mut member_api = support::api();
    let member = TaskComponent::register_with_process_sweep(
        &mut member_api,
        build_engine(root.path(), json!({})),
        Default::default(),
        ownership(root.path()),
        true,
        noop_sweep(),
    )
    .expect("member register");
    assert!(member.is_none());
    assert!(member_api.registered.tools.is_empty());
    assert!(member_api.registered.commands.is_empty());
    assert!(member_api.registered.message_renderers.is_empty());
    assert_eq!(
        member_api
            .registered
            .handlers
            .keys()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            EventKind::BeforeProviderRequest,
            EventKind::SessionBeforeCompact,
        ])
    );

    let mut disabled_api = support::api();
    disabled_api.set_flag("omo-task", FlagValue::Boolean(false));
    let disabled = TaskComponent::register_with_process_sweep(
        &mut disabled_api,
        build_engine(root.path(), json!({})),
        Default::default(),
        ownership(root.path()),
        false,
        noop_sweep(),
    )
    .expect("disabled register");
    assert!(disabled.is_none());
    assert!(disabled_api.registered.tools.is_empty());
    assert!(disabled_api.registered.message_renderers.is_empty());
    assert_eq!(
        disabled_api
            .registered
            .handlers
            .keys()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            EventKind::BeforeProviderRequest,
            EventKind::SessionBeforeCompact,
            EventKind::SessionStart,
        ])
    );

    let mut full_api = support::api();
    let full = TaskComponent::register(
        &mut full_api,
        build_engine(root.path(), json!({})),
        Default::default(),
        ownership(root.path()),
        false,
    )
    .expect("full register")
    .expect("full component");
    assert!(
        full_api
            .registered
            .handlers
            .contains_key(&EventKind::BeforeProviderRequest)
    );
    assert_eq!(
        full_api
            .registered
            .handlers
            .get(&EventKind::SessionBeforeCompact)
            .map(Vec::len),
        Some(2)
    );
    full.dispose();
}

async fn compact_outcomes(
    api: &ExtensionApi,
    ctx: &ExtensionContext,
) -> Vec<Result<EventResult, ExtensionFailure>> {
    let mut event = ExtensionEvent::SessionBeforeCompact(SessionBeforeCompactEvent {
        reason: CompactionReason::Manual,
        will_retry: false,
        request_id: "req".into(),
        preparation: CompactionPreparation {
            settings: CompactionSettings {
                enabled: true,
                reserve_tokens: 100,
                keep_recent_tokens: 100,
            },
            messages_to_summarize: Vec::new(),
            turn_prefix_messages: Vec::new(),
            tokens_before: 1000,
            first_kept_entry_id: "keep".into(),
            previous_summary: None,
            previous_chunk_log: None,
            anchor: None,
        },
        branch_entries: Vec::new(),
        custom_instructions: None,
        signal: AbortSignal::default(),
    });
    let mut results = Vec::new();
    if let Some(handlers) = api
        .registered
        .handlers
        .get(&EventKind::SessionBeforeCompact)
    {
        for handler in handlers {
            results.push(handler(&mut event, ctx).await);
        }
    }
    results
}

#[tokio::test]
async fn given_a_child_or_root_when_compacting_then_gate_cancels_only_when_child_has_allowlist_and_engine_cannot_refuse()
 {
    let child = child_context();
    let root = support::context();
    let cases = [
        (
            "cannot refuse + allowlist",
            false,
            Some(vec!["opencodex"]),
            true,
            true,
        ),
        (
            "refuses + allowlist",
            true,
            Some(vec!["opencodex"]),
            true,
            false,
        ),
        ("cannot refuse + unset", false, None, true, false),
        (
            "root + cannot refuse + allowlist",
            false,
            Some(vec!["opencodex"]),
            false,
            false,
        ),
    ];
    for (label, engine_refuses, allowed, is_child, expect_cancel) in cases {
        let mut api = support::api();
        let config = match allowed {
            Some(list) => json!({ "task": { "allowedProviders": list } }),
            None => json!({}),
        };
        register_delegated_provider_gate_with_env(
            &mut api,
            Arc::new(move || config.clone()),
            Some(Arc::new(move || engine_refuses)),
            &BTreeMap::new(),
        );
        let ctx = if is_child { &child } else { &root };
        let outcomes = compact_outcomes(&api, ctx).await;
        assert_eq!(outcomes.len(), 1, "{label}");
        let result = outcomes.into_iter().next().expect("outcome").expect("ok");
        if expect_cancel {
            assert!(
                matches!(
                    result,
                    EventResult::SessionBefore(SessionBeforeEventResult {
                        cancel: Some(true),
                        ..
                    })
                ),
                "{label}: expected compaction cancel"
            );
        } else {
            assert!(
                matches!(result, EventResult::None),
                "{label}: expected compaction left alone"
            );
        }
    }
}

struct RecordingAbortChildSession {
    aborts: Arc<Mutex<Vec<Option<AbortSource>>>>,
}

impl ToolSessionManager for RecordingAbortChildSession {
    fn session_id(&self) -> &str {
        "child-session"
    }

    fn session_file(&self) -> Option<&Path> {
        None
    }
}

impl SessionManager for RecordingAbortChildSession {
    fn is_spawned_child(&self) -> bool {
        true
    }

    fn get_entries(&self) -> Vec<SessionEntry> {
        vec![]
    }

    fn get_branch(&self) -> Vec<SessionEntry> {
        vec![]
    }

    fn get_leaf_id(&self) -> Option<String> {
        None
    }

    fn get_session_name(&self) -> Option<String> {
        None
    }

    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        Some(self)
    }
}

impl ExtensionContextActions for RecordingAbortChildSession {
    fn get_model(&self) -> Option<Model> {
        None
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
    fn abort(&self, source: Option<AbortSource>) {
        self.aborts.lock().expect("aborts").push(source);
    }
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
    fn shutdown(&self) {
        panic!("unexpected shutdown")
    }
    fn get_context_usage(&self) -> Option<ContextUsage> {
        None
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        panic!("unexpected settings")
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        None
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
        None
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        panic!("unexpected settings")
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

#[tokio::test]
async fn given_a_running_child_and_no_allowlist_when_allowed_providers_turns_on_then_its_next_request_is_refused()
 {
    let allowed: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(None));
    let reader = Arc::clone(&allowed);
    let mut api = support::api();
    register_delegated_provider_gate_with_probe(
        &mut api,
        Arc::new(move || match reader.lock().expect("allowed").clone() {
            Some(list) => json!({ "task": { "allowedProviders": list } }),
            None => json!({}),
        }),
        Some(Arc::new(|| true)),
    );
    let child = child_context();
    let unlisted = model("opengateway", "glm-5.3");
    assert_eq!(
        request_outcome(&api, Some(unlisted.clone()), &child).await,
        "sent"
    );
    *allowed.lock().expect("allowed") = Some(vec!["opencodex".to_string()]);
    let refused = request_outcome(&api, Some(unlisted), &child).await;
    assert!(
        refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{refused}"
    );
}

#[tokio::test]
async fn given_a_spawned_child_on_an_engine_that_cannot_refuse_when_any_request_goes_out_then_its_turn_is_aborted_and_the_engine_refusal_is_thrown()
 {
    let aborts = Arc::new(Mutex::new(Vec::new()));
    let mut child = support::context();
    child.session_manager = Arc::new(RecordingAbortChildSession {
        aborts: Arc::clone(&aborts),
    });
    let root = support::context();
    let mut api = support::api();
    register_delegated_provider_gate_with_env(
        &mut api,
        Arc::new(|| json!({ "task": { "allowedProviders": ["opencodex"] } })),
        Some(Arc::new(|| false)),
        &BTreeMap::new(),
    );

    let unlisted = request_outcome(&api, Some(model("opengateway", "glm-5.3")), &child).await;
    let listed = request_outcome(&api, Some(model("opencodex", "glm-5.3")), &child).await;

    assert!(
        unlisted.starts_with(&format!(
            "{DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR}: "
        )),
        "{unlisted}"
    );
    assert!(
        listed.starts_with(&format!(
            "{DELEGATION_REFUSED_ENGINE_CANNOT_ENFORCE_ERROR}: "
        )),
        "{listed}"
    );
    assert_eq!(
        *aborts.lock().expect("aborts"),
        vec![Some(AbortSource::System), Some(AbortSource::System)]
    );
    assert_eq!(
        request_outcome(&api, Some(model("opengateway", "glm-5.3")), &root).await,
        "sent"
    );
}

#[tokio::test]
async fn given_a_child_or_member_session_whose_header_lost_its_ancestry_when_an_unlisted_request_goes_out_then_it_is_still_refused()
 {
    let root = support::context();
    for role in ["child", "member"] {
        let mut api = support::api();
        api.profile
            .session_context
            .insert("role".to_string(), role.to_string());
        api.profile
            .session_context
            .insert("task_id".to_string(), "st_1".to_string());
        register_delegated_provider_gate_with_probe(
            &mut api,
            Arc::new(|| json!({ "task": { "allowedProviders": ["opencodex"] } })),
            Some(Arc::new(|| true)),
        );
        let refused = request_outcome(&api, Some(model("opengateway", "glm-5.3")), &root).await;
        assert!(
            refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
            "{role}: {refused}"
        );
        assert_eq!(
            request_outcome(&api, Some(model("opencodex", "glm-5.3")), &root).await,
            "sent",
            "{role}"
        );
    }
}

#[tokio::test]
async fn given_a_process_child_or_member_identified_only_by_env_when_unlisted_request_goes_out_then_it_is_refused()
 {
    let root = support::context();
    for (env_key, env_value) in [
        ("OMO_SENPI_TASK_RPC_CHILD", "1"),
        ("SENPI_TASK_MEMBER", "worker"),
    ] {
        let mut api = support::api();
        let env = BTreeMap::from([(env_key.to_string(), env_value.to_string())]);
        register_delegated_provider_gate_with_env(
            &mut api,
            Arc::new(|| json!({ "task": { "allowedProviders": ["opencodex"] } })),
            Some(Arc::new(|| true)),
            &env,
        );
        let refused = request_outcome(&api, Some(model("opengateway", "glm-5.3")), &root).await;
        assert!(
            refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
            "{env_key}: {refused}"
        );
        assert_eq!(
            request_outcome(&api, Some(model("opencodex", "glm-5.3")), &root).await,
            "sent",
            "{env_key}"
        );
    }

    let mut default_api = support::api();
    register_delegated_provider_gate(
        &mut default_api,
        Arc::new(|| json!({ "task": { "allowedProviders": ["opencodex"] } })),
    );
    let child = child_context();
    let refused =
        request_outcome(&default_api, Some(model("opengateway", "glm-5.3")), &child).await;
    assert!(
        refused.starts_with(&format!("{PROVIDER_REQUEST_REFUSED_ERROR}: ")),
        "{refused}"
    );
}
