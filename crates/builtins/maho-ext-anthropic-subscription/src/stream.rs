use maho_ai::{
    model::Model,
    types::{
        AssistantMessageEvent as Event, ContentBlock, Context, DoneReason, ErrorReason,
        SimpleStreamOptions, StopReason, TextContent,
    },
    utils::event_stream::{AssistantMessageEventStream, create_assistant_message_event_stream},
};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub const NATIVE_COMPACTION_WHILE_SENPI_OWNS: &str = "Claude Code compacted this session natively although senpi owns compaction on this lane (compactionOwner: \"senpi\"); the turn was stopped so only one side compacts. Run /compact, or set anthropicSubscriptionProvider.compactionOwner to \"sdk\" to let Claude Code compact.";

fn lane_name(lane: crate::auth_lane::TokenInjection) -> &'static str {
    match lane {
        crate::auth_lane::TokenInjection::Ambient => "ambient",
        crate::auth_lane::TokenInjection::OAuthSlots => "oauth-slots",
        crate::auth_lane::TokenInjection::ConfigDir => "config-dir",
        crate::auth_lane::TokenInjection::ClaudeCli => "claude-cli",
    }
}

/// The auth-block recovery `reload`: the stored slots, so recovery sees what it wrote.
fn stored_slots_reload<'a>(
    pool: &'a crate::auth_lane::ManagedPool,
    store: &'a dyn maho_ai::auth::types::CredentialStore,
) -> Box<
    dyn Fn() -> crate::auth_block_recovery::BorrowedFuture<'a, Vec<crate::accounts::AccountSlot>>
        + Send
        + Sync
        + 'a,
> {
    Box::new(
        move || -> crate::auth_block_recovery::BorrowedFuture<'a, Vec<crate::accounts::AccountSlot>> {
            Box::pin(pool.reload_accounts(store))
        },
    )
}

/// senpi `recoverAuthBlockedSlots` before the turn's first attempt: an auth-blocked account due for its re-probe is
/// refreshed first, so the probe sends fresh material.
async fn recover_auth_blocks(
    pool: &mut crate::auth_lane::ManagedPool,
    deps: &StreamDeps,
    signal: maho_ai::utils::abort::AbortSignal,
    model: &str,
) -> anyhow::Result<()> {
    let flow = deps.refresh.clone();
    let refresher: crate::auth_block_recovery::SlotRefresher = Arc::new(
        move |refresh: String,
              signal: maho_ai::utils::abort::AbortSignal|
              -> crate::auth_block_recovery::RecoveryFuture<
            maho_ai::auth::types::OAuthCredential,
        > {
            let flow = flow.clone();
            Box::pin(async move {
                flow.refresh(
                    &maho_ai::auth::types::OAuthCredential::new(String::new(), refresh, 0.0),
                    &signal,
                )
                .await
            })
        },
    );
    let now = (deps.now)() as f64;
    let model = model.to_owned();
    let pool_ref = &*pool;
    let store = deps.store.as_ref();
    let accounts = crate::auth_block_recovery::recover_auth_blocked_slots(
        crate::auth_block_recovery::AuthBlockRecoveryInput {
            store,
            provider_id: crate::auth_lane::PROVIDER_ID,
            accounts: pool.accounts.clone(),
            refresher,
            signal,
            is_grant_rejected: Arc::new(crate::auth_lane::is_grant_rejected),
            reload: stored_slots_reload(pool_ref, store),
            is_usable: Box::new(move |account: &crate::accounts::AccountSlot| {
                !crate::affinity::is_blocked_for(account, now, Some(&model))
            }),
            claude_cli_status: Some(claude_cli_status(pool_ref, deps)),
            now,
            transient_error: Box::new(|error: anyhow::Error| {
                if crate::auth_lane::is_store_busy(&error) {
                    error
                } else {
                    crate::auth_lane::refresh_failure(&error)
                }
            }),
        },
    )
    .await?;
    // A slot that must sign in again is never selected, like a removed one, and neither is a stored CLI slot whose
    // account dir id is unusable (omo#12228). With none left the turn names them.
    let signed_out = crate::sign_in_again::sign_in_required_accounts(&accounts);
    pool.accounts = accounts
        .into_iter()
        .filter(crate::sign_in_again::is_servable_account_slot)
        .collect();
    if pool.accounts.is_empty() {
        return Err(crate::sign_in_again::ClaudeSignInRequiredError::new(&signed_out).into());
    }
    Ok(())
}

/// senpi `activeBoundary.claudeCliAuthStatus`: `claude auth status` in one CLI-store account dir, the auth-block
/// re-probe of a `claude-cli` slot.
fn claude_cli_status<'a>(
    pool: &'a crate::auth_lane::ManagedPool,
    deps: &'a StreamDeps,
) -> crate::auth_block_recovery::ClaudeCliStatusReader<'a> {
    Box::new(move |slot: &crate::accounts::AccountSlot| {
        let config_dir = crate::claude_cli_account_dir::account_dir_for(
            &deps.agent_dir,
            slot.dir_id.as_deref().unwrap_or_default(),
        );
        Box::pin(async move {
            let run = crate::claude_cli_process::ClaudeCliRun {
                executable: &deps.executable,
                config_dir: config_dir?,
                parent_env: &pool.environment,
            };
            Ok(crate::claude_cli_auth_status::read_claude_cli_auth_status(
                &run,
                crate::claude_cli_process::DEFAULT_SHORT_COMMAND_TIMEOUT_MS,
            )
            .await)
        })
    })
}

pub struct StreamDeps {
    pub executable: PathBuf,
    pub source: Option<crate::executable::ExecutableSource>,
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub settings: crate::settings::ProviderSettings,
    pub store: Arc<dyn maho_ai::auth::types::CredentialStore>,
    pub refresh: Arc<dyn maho_ai::auth::types::OAuthAuth>,
    pub registry: Arc<tokio::sync::Mutex<crate::session_stream::SessionRegistry>>,
    pub watch: Arc<std::sync::Mutex<crate::tool_watch::ToolWatch>>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The lane boundary for a linked slot (senpi `activeBoundary`): clock, Keychain read, renewal deadline.
    pub linked_boundary: crate::claude_cli_linked_login::LinkedBoundary,
}

/// A turn that fails before any SDK work (senpi `stream.ts` catch path): one error event carrying
/// `message`, then the end of the stream.
pub fn failed_stream(model: &Model, message: &str) -> AssistantMessageEventStream {
    let stream = create_assistant_message_event_stream();
    let mut output = crate::stream_events::StreamEventContext::new(
        model.clone(),
        maho_ai::utils::diagnostics::now_ms(),
        BTreeMap::new(),
    )
    .output;
    output.stop_reason = StopReason::Error;
    output.error_message = Some(message.to_owned());
    stream.push(Event::Error {
        reason: ErrorReason::Error,
        error: output,
    });
    stream.end(None);
    stream
}

pub fn stream_anthropic_subscription(
    model: Model,
    context: Context,
    options: Option<SimpleStreamOptions>,
    deps: StreamDeps,
) -> AssistantMessageEventStream {
    let stream = create_assistant_message_event_stream();
    let events = stream.clone();
    tokio::spawn(async move {
        // The lane sends through the Claude Code subprocess, not an HTTP payload, so the request hook sees the turn's
        // context (read-only) before anything starts and can refuse it (senpi#8465).
        if let Some(options) = options.as_ref() {
            let payload = json!({
                "model": model.id.clone(),
                "systemPrompt": context.system_prompt.clone(),
                "messages": context.messages.clone(),
            });
            if let Err(error) = options
                .stream
                .request
                .apply_payload_hook(&payload, &model, None)
                .await
            {
                let mut mapper = crate::stream_events::StreamEventContext::new(
                    model.clone(),
                    (deps.now)(),
                    BTreeMap::new(),
                );
                mapper.output.stop_reason = StopReason::Error;
                mapper.output.error_message = Some(error);
                events.push(Event::Error {
                    reason: ErrorReason::Error,
                    error: mapper.output,
                });
                events.end(None);
                return;
            }
        }
        let signal = options
            .as_ref()
            .and_then(|options| options.stream.request.signal.clone());
        let mut mapper = crate::stream_events::StreamEventContext::new(
            model.clone(),
            (deps.now)(),
            BTreeMap::new(),
        );
        let request = options
            .as_ref()
            .and_then(|options| options.stream.request.env.as_ref());
        let pool = crate::auth_lane::managed_pool(
            deps.store.as_ref(),
            &deps.settings,
            &deps.environment,
            request,
            &deps.agent_dir,
        )
        .await;
        let (mut pool, pool_error) = match pool {
            Ok(pool) => (pool, None),
            Err(error) => (None, Some(error)),
        };
        let mut pool_error = pool_error;
        // senpi#5600: duplicate Claude CLI account dirs left by a re-link are signed out and removed after a
        // successful pool load, outside its store lock, serialized per `agent_dir` and non-blocking so stream
        // startup never stalls on `claude auth logout`.
        if pool_error.is_none() {
            let retire_store = Arc::clone(&deps.store);
            let retire_agent_dir = deps.agent_dir.clone();
            let retire_environment = deps.environment.clone();
            let retire_executable = deps.executable.clone();
            let retire_source = deps.source;
            let retire_signal = signal.clone();
            tokio::spawn(async move {
                let retire_resolve: crate::executable::ExecutableResolver = Arc::new(
                    move || -> anyhow::Result<(
                        PathBuf,
                        Option<crate::executable::ExecutableSource>,
                    )> {
                        Ok((retire_executable.clone(), retire_source))
                    },
                );
                crate::claude_cli_account_retire::retire_duplicates_in_store(
                    retire_store.as_ref(),
                    &retire_agent_dir,
                    &retire_environment,
                    &retire_resolve,
                    retire_signal.as_ref(),
                    &|message| maho_ext_api::diagnostic(&message),
                )
                .await;
            });
        }
        let session = options.as_ref().and_then(|options| {
            options
                .stream
                .request
                .affinity_session_id
                .as_deref()
                .or(options.stream.session_id.as_deref())
        });
        let account_fallback = crate::settings::account_fallback(&deps.settings);
        // omo#10146: an invalid `accountStrategy` fails the turn, and that refusal wins over an earlier pool
        // failure, as senpi loads the settings before the pool.
        let account_strategy = match crate::settings::account_strategy(&deps.settings) {
            Ok(strategy) => strategy,
            Err(error) => {
                pool_error = Some(error);
                None
            }
        };
        let weekly_reset_tie_break = crate::settings::weekly_reset_tie_break(&deps.settings);
        // The effective `env` of the settings files this stream's queries load (senpi#2988 item 4): a lifetime set
        // there is what Claude Code will actually use, so the pin must see it. Resolved once per stream.
        let settings_env = crate::claude_settings_env::resolve_query_settings_env(
            &deps.cwd,
            &deps.settings,
            &deps.environment,
        );
        let rechecked_accounts = options
            .as_ref()
            .filter(|options| {
                options.stream.request.stream_kind == Some(maho_ai::types::StreamKind::Main)
            })
            .and_then(|_| {
                crate::limit_recheck::accounts_for_turn(&deps.agent_dir, session, &context)
            });
        // senpi#8850: a session that keeps no transcript is never resident and never writes a frames seed.
        let ephemeral_session = options
            .as_ref()
            .map(|options| {
                options
                    .stream
                    .extra
                    .get("ephemeralSession")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        // senpi `residentAuthLaneMessages`: the account this session's SDK transcript lives under is preferred while
        // it can serve (senpi#2891). Only the resident lane passes it; a one-shot turn has no transcript to follow.
        let resident_lane = !ephemeral_session
            && options.as_ref().is_some_and(|options| {
                options.stream.request.stream_kind == Some(maho_ai::types::StreamKind::Main)
            })
            && deps
                .settings
                .values
                .get("resumeMode")
                .and_then(serde_json::Value::as_str)
                != Some("off");
        // A summary (or any other non-main request) belongs to the same session: prefer the live session's
        // account, or a restored binding's, exactly like the resident path does (senpi#2987).
        let preferred_account = match options
            .as_ref()
            .and_then(|options| options.stream.session_id.as_deref())
        {
            Some(session) => {
                let registry = deps.registry.lock().await;
                registry
                    .entries
                    .get(session)
                    .map(|entry| entry.account_name.clone())
                    .or_else(|| {
                        registry
                            .bindings
                            .get(session)
                            .map(|binding| binding.account_name)
                    })
            }
            None => None,
        };
        if pool_error.is_none()
            && let Some(pool) = pool.as_mut()
            && let Err(error) = recover_auth_blocks(
                pool,
                &deps,
                signal
                    .clone()
                    .unwrap_or_else(|| maho_ai::utils::abort::AbortController::new().signal()),
                &model.id,
            )
            .await
        {
            pool_error = Some(error);
        }
        let (warm_account, turn_key) = crate::cold_seat_budget::cold_seat_identity(
            resident_lane,
            preferred_account.as_deref(),
            &serde_json::to_value(&context).unwrap_or_default(),
        );
        let mut failover = pool.as_ref().map(|pool| {
            crate::failover::FailoverTurn::new(
                &pool.accounts,
                crate::failover::FailoverTurnOptions {
                    store: deps.store.as_ref(),
                    provider: crate::auth_lane::PROVIDER_ID,
                    model: Some(&model.id),
                    session_key: session,
                    warm_account,
                    turn_key: turn_key.as_deref(),
                    account_fallback: Some(account_fallback),
                    base_block_ms: crate::failover::DEFAULT_RATE_LIMIT_BLOCK_MS,
                    now: (deps.now)() as f64,
                    persist_blocks: !maho_core::linked_sign_in::is_linked_sign_in_store(
                        deps.agent_dir.join("auth.json"),
                    ),
                    agent_dir: Some(&deps.agent_dir),
                    rechecked_accounts,
                },
            )
        });
        let mut retry_account = None;
        let mut started = false;
        let mut asked_legacy_long_context = false;
        let mut long_context_retried = false;
        let mut cold_seed_attempt = false;
        let mut cold_seed_estimate = None;
        let mut native_compaction_stopped = false;
        // sensi#8628: a one-shot request the API refuses for its cache breakpoints is sent once more without
        // senpi's breakpoint.
        let mut one_shot_breakpoint_enabled = true;
        // Whether the last attempt really sent senpi's one-shot cache breakpoint: only such a request can be
        // retried for refusing it.
        let mut one_shot_breakpoint_sent = false;
        let senpi_owns_compaction =
            crate::settings::resolve_compaction_owner(&deps.settings) == "senpi";
        let context_window =
            crate::context_window::planned_context_window_now(&model.id, model.context_window);
        let mut started_at = 0.0;
        // account-context.ts: the account of the attempt that produced the turn's error, never another attempt's.
        let mut attempt_account: Option<crate::account_context::AccountContext>;
        let outcome = loop {
            let cli_pin = crate::account_command::session_pin(session);
            let affinity = pool.as_ref().map(|pool| crate::affinity::AffinityOptions {
                session_id: session,
                pinned_account: cli_pin.as_deref().or(pool.pinned_account.as_deref()),
                pin_source: if cli_pin.is_some() {
                    Some(crate::affinity::PinSource::Cli)
                } else {
                    pool.pin_source
                },
                account_fallback: Some(account_fallback),
                preferred_account: preferred_account.as_deref(),
                account_order: pool.account_order.as_deref(),
                account_strategy,
                weekly_reset_tie_break: Some(weekly_reset_tie_break),
                model: Some(&model.id),
                ..Default::default()
            });
            let select = |accounts: &[crate::accounts::AccountSlot]| {
                let affinity = affinity
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no managed pool"))?;
                Ok(crate::affinity::select_account(
                    accounts,
                    affinity,
                    (deps.now)() as f64,
                )?)
            };
            let mut query = None;
            let mut selected = None;
            let mut login_probe: Option<crate::auth_lane::LoginProbe> = None;
            let mut visible = false;
            // senpi `onAttemptStart` (senpi#4152): identity and usage belong to the attempt that produced them.
            mapper.begin_attempt();
            attempt_account = None;
            let outcome: anyhow::Result<()> = async {
            if let Some(error) = pool_error.take() { return Err(error); }
            crate::session_cwd::require_anthropic_subscription_cwd(Some(&deps.cwd))?;
            if let Some(signal) = &signal { signal.throw_if_aborted()?; }
            started_at = (deps.now)() as f64;
            let (lane, environment, account, credential_digest, verify_initialization) = match pool.as_ref() {
                Some(pool) => {
                    let failover = failover.as_mut().expect("managed failover");
                    let rotation_consented = maho_core::provider_consent::rotation_consented_in_agent_dir(
                        &deps.agent_dir.to_string_lossy(),
                        crate::auth_lane::PROVIDER_ID,
                    );
                    let mut slot = if let Some(slot) = retry_account.take() {
                        slot
                    } else if failover.accounts.len() > 1
                        && !rotation_consented
                        && pool_error.is_none()
                    {
                        let accounts = &failover.accounts;
                        let pin = cli_pin.as_deref().or(pool.pinned_account.as_deref());
                        pin.and_then(|name| accounts.iter().find(|s| s.name == name))
                            .or_else(|| accounts.first())
                            .cloned()
                            .ok_or_else(|| anyhow::anyhow!("no accounts available"))?
                    } else {
                        failover.select((deps.now)() as f64, select)?
                    };
                    selected = Some(slot.clone());
                    // The one cold seat this turn may use (oh-my-openagent#10304): the same admission run_failover
                    // makes, so a stream turn cannot seed seat after seat.
                    failover.admit_cold_seat(&slot, (deps.now)() as f64)?;
                    pool.refresh_for_attempt(deps.store.as_ref(), &mut slot, (deps.now)() as f64, signal.clone().unwrap_or_else(|| maho_ai::utils::abort::AbortController::new().signal()), deps.refresh.clone()).await?;
                    // The failover verdict compares the token this attempt sent, so it carries the refreshed material.
                    selected = Some(slot.clone());
                    let prepared = crate::auth_lane::prepared_environment(&pool.environment, pool.lane, &slot, &deps.agent_dir, (deps.now)() as u64, &deps.linked_boundary, &crate::auth_lane::LinkedRunInput { executable: Some(deps.executable.clone()), model: Some(model.id.clone()), signal: signal.clone() }).await?;
                    login_probe = prepared.login_probe;
                    // auth-lane.ts: `pinSource: input.pinnedAccount !== undefined ? "cli" : pool.pinSource`.
                    let attempt = crate::account_context::AttemptAccount { account_name: &slot.name, accounts: &failover.accounts, auth_lane: prepared.lane, pin_source: if cli_pin.is_some() { Some(crate::affinity::PinSource::Cli) } else { pool.pin_source } };
                    attempt_account = Some(crate::account_context::attempt_account_context(&attempt));
                    crate::account_context::log_attempt_account(&attempt, options.as_ref().and_then(|options| options.stream.session_id.as_deref()), &deps.agent_dir);
                    (prepared.lane, prepared.env, slot.name, Some(prepared.credential_digest), prepared.verify_initialization)
                },
                None => {
                    let attempt = crate::account_context::AttemptAccount { account_name: "ambient", accounts: &[], auth_lane: crate::auth_lane::TokenInjection::Ambient, pin_source: None };
                    attempt_account = Some(crate::account_context::attempt_account_context(&attempt));
                    crate::account_context::log_attempt_account(&attempt, options.as_ref().and_then(|options| options.stream.session_id.as_deref()), &deps.agent_dir);
                    (crate::auth_lane::TokenInjection::Ambient, crate::auth_lane::ambient_environment(&deps.environment, request), "ambient".into(), None, false)
                },
            };
            let model_json = serde_json::to_value(&model)?; let context_json = serde_json::to_value(&context)?;
            if let Some(overflow) = crate::cold_seed_budget::fixed_overhead_overflow(context_window, context_json["systemPrompt"].as_str(), context_json.get("tools").filter(|tools| !tools.is_null()), crate::cold_seed_budget::cold_seed_calibration(options.as_ref().and_then(|options| options.stream.session_id.as_deref()))) { return Err(overflow.into()); }
            let resolved = crate::tools::resolve_tools(context_json["tools"].as_array().map(Vec::as_slice));
            mapper.custom_tool_name_to_pi = resolved.to_pi.clone();
            let tool_note = options.as_ref().and_then(|options| options.stream.session_id.as_deref()).and_then(|session| {
                let mut watch = deps.watch.lock().expect("tool watch");
                let messages = context_json["messages"].as_array().expect("messages");
                watch.reconcile(session, messages); watch.prompt_note(session, messages, &resolved.to_sdk)
            });
            let options_json = match &options {
                Some(options) => json!({"toolChoice":options.tool_choice,"reasoning":options.reasoning,"thinkingBudgets":options.thinking_budgets,"ephemeralSession":options.stream.extra.get("ephemeralSession").cloned().unwrap_or(serde_json::Value::Null),"sessionGrants":options.stream.request.session_grants}),
                None => json!({}),
            };
            if let Some(session) = options.as_ref().and_then(|options|options.stream.session_id.as_deref()) {
                let mode=crate::settings::resolve_prompt_mode(&deps.settings);
                if let Some(guidance)=crate::guidance::PRESET_APPEND_DEPRECATION.lock().expect("prompt guidance").guidance(&mode.mode,mode.conflict,session) {
                    mapper.output.diagnostics.get_or_insert_with(Vec::new).push(maho_ai::utils::diagnostics::create_assistant_message_diagnostic("claude_sdk_oauth_deprecation",&maho_ai::utils::diagnostics::Thrown::Value(json!(guidance)),None));
                }
            }
            let mut configuration = crate::options::build_query_configuration(crate::options::QueryOptionsInput { model: &model_json, context: &context_json, stream_options: &options_json, settings: &deps.settings, lane, cwd: &deps.cwd, agent_dir: &deps.agent_dir, config_directory: ".omo", tools: Some(&resolved.sdk_tools), executable: deps.executable.to_str(), session_id: options.as_ref().and_then(|options|options.stream.session_id.as_deref()) })?;
            asked_legacy_long_context = crate::context_window::asks_legacy_long_context(configuration["model"].as_str());
            if options.as_ref().is_none_or(|options| options.tool_choice != Some(maho_ai::types::ToolChoice::None)) && !resolved.custom_tools.is_empty() { configuration["customTools"] = json!(resolved.custom_tools); }
            let resident = if ephemeral_session { None } else { options.as_ref().filter(|_| resident_lane).and_then(|options| options.stream.session_id.as_deref()) };
            if !ephemeral_session && resident.is_none() && options.as_ref().is_some_and(|options| options.stream.request.stream_kind == Some(maho_ai::types::StreamKind::Main)) {
                // Settings are read per turn, so this is the first admission to see a reload or edit that turned the lane
                // off: close the resident process it left now, not at the idle reaper (senpi#5580).
                if deps.settings.values.get("resumeMode").and_then(serde_json::Value::as_str) == Some("off")
                    && let Some(session) = options.as_ref().and_then(|options| options.stream.session_id.as_deref())
                    && let Err(error) = deps.registry.lock().await.close(session).await
                {
                    maho_ext_api::diagnostic(&format!("Anthropic Subscription could not close the resident session after resumeMode turned off: {error}"));
                }
                mapper.output.diagnostics.get_or_insert_with(Vec::new).push(maho_ai::utils::diagnostics::AssistantMessageDiagnostic { kind: "claude_sdk_oauth_session_continuity".into(), timestamp: (deps.now)(), error: None, details: Some({ let off = deps.settings.values.get("resumeMode").and_then(serde_json::Value::as_str) == Some("off"); let mut details = json!({"kind":"disabled","reason":if off {"resume_mode_off"} else {"registry_miss"}}); if off { details["settingSource"] = json!(deps.settings.resume_mode_source.unwrap_or("global")); } details }.as_object().expect("details").clone()) });
            }
            if let Some(session) = resident {
                let lane_name = lane_name(lane);
                let mut registry = deps.registry.lock().await;
                let mut saw_stream = false;
                // senpi checks `compact_boundary` in the loop both lanes share; the resident turn delivers through a
                // callback, so the boundary is recorded here and the turn is stopped once the registry returns it.
                let mut native_compaction = false;
                let result = registry.turn(crate::session_stream::ResidentInput { session, account: &account, model: &model.id, context: &context_json, options: &configuration, executable: &deps.executable, environment: &environment, auth_lane: lane_name, custom: &resolved.to_sdk, tool_note: tool_note.as_deref(), now: (deps.now)() as u64, transcript_available: true, signal: signal.as_ref(), credential_digest: credential_digest.as_deref(), context_window, seed_model: Some(&model), cold_seed_replay: if ephemeral_session { Some("flat") } else { Some(crate::settings::resolve_cold_seed_replay(&deps.settings)) }, reseed: None, verify_initialization }, |message| {
                    crate::auth_attempt::record_limit_windows(&message, &account);
                    if native_compaction { return; }
                    if senpi_owns_compaction && message["type"] == "system" && message["subtype"] == "compact_boundary" { native_compaction = true; return; }
                    if !started { events.push(Event::Start { partial: mapper.output.clone() }); started = true; }
                    if message["type"] == "stream_event" { saw_stream = true; visible |= matches!(message["event"]["type"].as_str(), Some("content_block_start" | "content_block_delta" | "content_block_stop")); for event in mapper.apply_stream_event(&message["event"]) { events.push(event); } }
                    else if message["type"] == "assistant" { mapper.note_response_id(message["message"]["id"].as_str()); if !saw_stream && message["message"]["usage"].is_object() { crate::stream_protocol::update_usage(&model, &mut mapper.output, &message["message"]["usage"], crate::stream_protocol::UsageScope::RequestStart); } }
                    else if message["type"] == "result" {
                        crate::stream_protocol::update_usage(&model, &mut mapper.output, &message["usage"], crate::stream_protocol::UsageScope::Query);
                        if mapper.output.stop_reason != StopReason::ToolUse && !message["stop_reason"].is_null() { mapper.output.stop_reason = crate::stream_protocol::map_stop_reason(message["stop_reason"].as_str()); }
                        if !saw_stream { mapper.output.content.push(ContentBlock::Text(TextContent { text: message["result"].as_str().unwrap_or_default().into(), ..Default::default() })); }
                    }
                }).await;
                if native_compaction {
                    // Nothing after the boundary reached the turn. Close the process that compacted, so the next turn
                    // rebuilds the session from senpi's history instead of resuming the compacted transcript.
                    native_compaction_stopped = true;
                    if let Err(error) = registry.close(session).await {
                        maho_ext_api::diagnostic(&format!("Anthropic Subscription could not close the natively compacted session: {error}"));
                    }
                    anyhow::bail!(NATIVE_COMPACTION_WHILE_SENPI_OWNS);
                }
                if let Some(shape) = registry.dispatch_shapes.get(session) {
                    cold_seed_attempt = shape.cold_seed;
                    cold_seed_estimate = shape.estimated_tokens;
                }
                if let Some((rejected_index, recovered_index)) = registry.checkpoint_recoveries.remove(session) {
                    maho_ext_api::diagnostic(&format!("claude_sdk_oauth_checkpoint_recovered {}", json!({"rejectedIndex":rejected_index,"recoveredIndex":recovered_index})));
                }
                if let Some(generation) = registry.entries.get(session).filter(|entry| entry.evictable()).map(|entry| entry.pump.generation) {
                    if let Some(reaper) = registry.reapers.remove(session) { reaper.abort(); }
                    registry.reapers.insert(session.into(), crate::session_reaper::schedule(&deps.registry, session.into(), generation, deps.now.clone()));
                }
                if let Some(observation) = registry.last_decisions.get(session) {
                    mapper.output.diagnostics.get_or_insert_with(Vec::new).push(maho_ai::utils::diagnostics::AssistantMessageDiagnostic { kind: "claude_sdk_oauth_session_continuity".into(), timestamp: (deps.now)(), error: None, details: Some(serde_json::to_value(observation).expect("observation serialization").as_object().expect("details").clone()) });
                }
                if let Err(error) = &result
                    && let Some(failure) = error.downcast_ref::<crate::errors::SdkResultFailure>()
                    && let Some(usage) = &failure.usage {
                    crate::stream_protocol::update_usage(&model, &mut mapper.output, usage, crate::stream_protocol::UsageScope::Query);
                }
                let result = result?;
                if result.aborted { anyhow::bail!("Operation aborted"); }
                return Ok(());
            }
            // The one-shot prompt is built after this, for the lane this attempt resolved (senpi#2982).
            let mut host = deps.environment.clone();
            if let Some(request) = request { host.extend(request.iter().map(|(key, value)| (key.clone(), value.clone()))); }
            // Only the settings files this attempt loads can set its lifetime: managed lanes load none (senpi#2988).
            let loads_settings = configuration["settingSources"].as_array().is_some_and(|sources| !sources.is_empty());
            let loaded_settings_env = settings_env.as_ref().filter(|_| loads_settings);
            // Claude Code's own login is a subscription or an API key, and its account says which: ask it, unless a
            // lifetime is set by hand or a first message has no history to mark (senpi#2988). A lifetime set by hand
            // pins on this first call without touching options; only the ambient lane without one returns none.
            let mut one_shot_cache_ttl = crate::prompt_cache_ttl::pin_one_shot_prompt_cache_ttl(configuration.as_object_mut().expect("query options"), lane, &host, loaded_settings_env, None);
            if one_shot_cache_ttl.is_none()
                && lane == crate::auth_lane::TokenInjection::Ambient
                && crate::new_turn::history_length(
                    context_json["messages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|message| message["role"].as_str().unwrap_or_default()),
                ) > 0
            {
                // The login probe sees the environment the request runs with: the query's own variables win over
                // the lane environment, and a loaded settings file's env wins over both (prompt-cache-ttl.ts).
                // The probe keeps `settingSources: []` so no hook or MCP server runs; only its env is applied here.
                let mut probe_environment = environment.clone();
                if let Some(overrides) = configuration["env"].as_object() {
                    for (name, value) in overrides {
                        if let Some(value) = value.as_str() {
                            probe_environment.insert(name.clone(), value.to_owned());
                        }
                    }
                }
                if let Some(loaded_settings_env) = loaded_settings_env {
                    probe_environment.extend(loaded_settings_env.iter().map(|(name, value)| (name.clone(), value.clone())));
                }
                let ambient_ttl = crate::ambient_login::ambient_cache_ttl(&deps.executable, &probe_environment, &deps.cwd, signal.as_ref()).await;
                // An aborted probe answers five minutes like a failed one; stop here instead of pinning and spawning.
                if let Some(signal) = &signal { signal.throw_if_aborted()?; }
                one_shot_cache_ttl = crate::prompt_cache_ttl::pin_one_shot_prompt_cache_ttl(configuration.as_object_mut().expect("query options"), lane, &host, loaded_settings_env, Some(ambient_ttl));
            }
            let spawn = crate::sdk_boundary::SdkQueryHandle::spawn(&deps.executable, &configuration, &environment);
            let handle = match &signal {
                Some(signal) => maho_ai::utils::abort::race_with_abort_signal(spawn, signal).await??,
                None => spawn.await?,
            };
            // auth-lane.ts `claudeCliInitializationCheck`: fails the attempt closed on an inherited credential.
            if verify_initialization
                && let Err(leak) = crate::claude_cli_token_source::verify_claude_cli_initialization(&handle.initialization)
            {
                handle.close().await?;
                return Err(leak.into());
            }
            query = Some(handle);
            let messages = context_json["messages"].as_array().ok_or_else(|| anyhow::anyhow!("Context messages are not an array"))?;
            let breakpoint_ttl = if one_shot_breakpoint_enabled { one_shot_cache_ttl } else { None };
            one_shot_breakpoint_sent = breakpoint_ttl.is_some();
            let blocks = crate::prompt_bridge::build_prompt_blocks_with(messages, &resolved.to_sdk, tool_note.as_deref(), breakpoint_ttl, Some(&model));
            let blocks = crate::prompt_directive_dedupe::dedupe_registered_directive_blocks(&blocks).blocks;
            let handle = query.as_mut().expect("query started");
            handle.send(crate::prompt_bridge::prompt_message(blocks)).await?;
            let mut saw_stream = false;
            loop {
                let message = match &signal {
                    Some(signal) => maho_ai::utils::abort::race_with_abort_signal(handle.next(), signal).await?,
                    None => handle.next().await,
                };
                let Some(message) = message else { anyhow::bail!("Anthropic Subscription query ended before the turn result"); }; let message = message?;
                crate::auth_attempt::record_limit_windows(&message, &account);
                if let Some(refusal) = crate::refusal::refusal_error(&message) { return Err(refusal.into()); }
                if message["type"] == "assistant" && let Some(failure) = crate::errors::sdk_assistant_failure(&message) { anyhow::bail!(failure); }
                if message["type"] == "result" && let Some(failure) = crate::errors::sdk_result_failure(&message) {
                    if let Some(usage) = &failure.usage { crate::stream_protocol::update_usage(&model, &mut mapper.output, usage, crate::stream_protocol::UsageScope::Query); }
                    return Err(failure.into());
                }
                if !started { events.push(Event::Start { partial: mapper.output.clone() }); started = true; }
                if message["type"] == "stream_event" {
                    saw_stream = true;
                    visible |= matches!(message["event"]["type"].as_str(), Some("content_block_start" | "content_block_delta" | "content_block_stop"));
                    for event in mapper.apply_stream_event(&message["event"]) { events.push(event); }
                } else if message["type"] == "assistant" {
                    mapper.note_response_id(message["message"]["id"].as_str());
                    if !saw_stream && message["message"]["usage"].is_object() { crate::stream_protocol::update_usage(&model, &mut mapper.output, &message["message"]["usage"], crate::stream_protocol::UsageScope::RequestStart); }
                } else if message["type"] == "system" && message["subtype"] == "compact_boundary" && senpi_owns_compaction {
                    // The query was started with native auto-compact off: a boundary here means Claude Code compacted
                    // anyway. Fail the turn loudly instead of letting a second owner rewrite the transcript.
                    native_compaction_stopped = true;
                    anyhow::bail!(NATIVE_COMPACTION_WHILE_SENPI_OWNS);
                } else if message["type"] == "result" && message["subtype"] == "success" {
                    crate::stream_protocol::update_usage(&model, &mut mapper.output, &message["usage"], crate::stream_protocol::UsageScope::Query);
                    if mapper.output.stop_reason != StopReason::ToolUse && !message["stop_reason"].is_null() { mapper.output.stop_reason = crate::stream_protocol::map_stop_reason(message["stop_reason"].as_str()); }
                    if !saw_stream { mapper.output.content.push(ContentBlock::Text(TextContent { text: message["result"].as_str().unwrap_or_default().into(), ..Default::default() })); }
                    break;
                }
            }
            Ok(())
        }.await;
            let cleanup = match query {
                Some(query) => query.close().await,
                None => Ok(()),
            };
            let outcome = outcome.and(cleanup);
            let Err(error) = outcome else {
                if let (Some(failover), Some(slot)) = (failover.as_ref(), selected.as_ref()) {
                    failover
                        .on_success(&slot.name, started_at, (deps.now)() as f64)
                        .await;
                }
                break Ok(());
            };
            if signal
                .as_ref()
                .is_some_and(maho_ai::utils::abort::AbortSignal::aborted)
                || native_compaction_stopped
            {
                break Err(error);
            }
            let original = json!({"message":error.to_string()});
            // senpi#8628: a request refused for its cache breakpoints before any visible output is sent once
            // more without senpi's breakpoint.
            if !visible
                && one_shot_breakpoint_sent
                && crate::cold_seed_frames::is_cache_breakpoint_rejection(&error.to_string())
            {
                one_shot_breakpoint_enabled = false;
                mapper.output.diagnostics.get_or_insert_with(Vec::new).push(
                    maho_ai::utils::diagnostics::create_assistant_message_diagnostic(
                        "claude_sdk_oauth_cache_breakpoint_rejected",
                        &maho_ai::utils::diagnostics::Thrown::Value(json!(error.to_string())),
                        None,
                    ),
                );
                continue;
            }
            let classification = crate::long_context_retry::classify_for_request(
                &original,
                asked_legacy_long_context,
            );
            let (Some(failover), Some(slot)) = (failover.as_mut(), selected) else {
                // Ambient turns have no failover to absorb a refused 1M window: record it and retry once at the
                // standard window.
                if classification.kind == crate::errors::SdkErrorKind::LongContextUnavailable
                    && !visible
                    && !long_context_retried
                {
                    long_context_retried = true;
                    crate::long_context::mark_long_context_refused();
                    continue;
                }
                if classification.kind == crate::errors::SdkErrorKind::LongContextUnavailable {
                    break Err(crate::failover::ClassifiedSdkError {
                        classification,
                        original,
                        suppress_turn_retry: visible,
                        pool_state: None,
                    }
                    .into());
                }
                break Err(error);
            };
            if classification.kind == crate::errors::SdkErrorKind::AuthError
                && let Some(probe) = login_probe.as_ref()
            {
                let verdict =
                    crate::auth_lane::login_after_rejection(probe, &deps.linked_boundary).await;
                failover.note_login_after_rejection(verdict);
            }
            let step = match failover
                .on_failure(
                    &slot,
                    original,
                    classification,
                    visible,
                    (deps.now)() as f64,
                )
                .await
            {
                Ok(step) => step,
                Err(error) => break Err(error),
            };
            let (blocked, classification, stop) = match step {
                crate::failover::FailureStep::RetrySame {
                    account,
                    delay_ms,
                    long_context_refused,
                } => {
                    if long_context_refused {
                        crate::long_context::mark_long_context_refused();
                    }
                    if let Some(delay_ms) = delay_ms
                        && !crate::failover::retry_delay(delay_ms, signal.as_ref(), None).await
                    {
                        break Err(failover.last_error());
                    }
                    retry_account = failover.account(&account);
                    continue;
                }
                crate::failover::FailureStep::Reselect => {
                    retry_account = failover.account(&slot.name);
                    continue;
                }
                crate::failover::FailureStep::Rotate {
                    blocked,
                    classification,
                } => {
                    // A failed cold attempt stops the turn with the cold-seat limit instead of seeding a
                    // further seat (oh-my-openagent#10304): only a rotation verdict reaches this point, so a
                    // transient same-account retry or a non-retryable auth/400 failure keeps its own path.
                    if !visible
                        && let Some(cold_stop) = failover.cold_stop(&blocked, (deps.now)() as f64)
                    {
                        break Err(cold_stop);
                    }
                    (blocked, classification, None)
                }
                crate::failover::FailureStep::Stop {
                    blocked,
                    classification,
                    error,
                } => (blocked, classification, Some(error)),
            };
            crate::account_events::emit_provider_accounts_changed(crate::auth_lane::PROVIDER_ID);
            // SAFETY-DIVERGENCE(packages/claude-sdk-oauth/src/stream.ts): upstream rotates across accounts on rate limits without consent; mhc gates automatic rotation behind providerRiskConsent.<provider>:rotation.
            let rotation_consented = maho_core::provider_consent::rotation_consented_in_agent_dir(
                &deps.agent_dir.to_string_lossy(),
                crate::auth_lane::PROVIDER_ID,
            );
            if let Some(error) = stop {
                if (failover.accounts.len() <= 1 || rotation_consented)
                    && !error.suppress_turn_retry
                    && let Err(refusal) = select(&failover.accounts)
                    && refusal.is::<crate::affinity::AllAccountsBlockedError>()
                {
                    break Err(failover.selection_error(refusal));
                }
                break Err(error.into());
            }
            if failover.accounts.len() > 1 && !rotation_consented {
                if classification.kind == crate::errors::SdkErrorKind::RateLimit {
                    let notice = maho_core::provider_consent::append_rotation_notice(
                        &error.to_string(),
                        crate::auth_lane::PROVIDER_ID,
                        failover.accounts.len(),
                    );
                    break Err(anyhow::anyhow!("{notice}"));
                }
                break Err(error);
            }
            let next = match failover.select((deps.now)() as f64, select) {
                Ok(next) => next,
                Err(error) => break Err(failover.selection_error(error)),
            };
            crate::account_block_log::log_account_failover(
                &deps.agent_dir,
                crate::account_block_log::AccountFailoverRecord {
                    from: &blocked.name,
                    to: &next.name,
                    reason: crate::failover::kind_name(classification.kind),
                    detail: &error.to_string(),
                },
            );
            crate::account_events::emit_provider_account_failover(
                crate::auth_lane::PROVIDER_ID,
                &blocked.name,
                &next.name,
                classification.kind,
                options
                    .as_ref()
                    .and_then(|options| options.stream.session_id.as_deref())
                    .is_none(),
            );
            retry_account = Some(next);
        };
        // The commit boundary compares the last update with the message that ends the turn, and the recovery middleware
        // projects from updates only, so both have to see these.
        for content_index in mapper.settle_open_tool_arguments() {
            events.push(Event::ToolcallDelta {
                content_index,
                delta: String::new(),
                partial: mapper.output.clone(),
            });
        }
        match outcome {
            Ok(()) => events.push(Event::Done {
                reason: match mapper.output.stop_reason {
                    StopReason::ToolUse => DoneReason::ToolUse,
                    StopReason::Length => DoneReason::Length,
                    _ => DoneReason::Stop,
                },
                message: mapper.output,
            }),
            Err(error) => {
                // Unwinding the stopped attempt kept a retry checkpoint on the Claude Code session that just compacted
                // natively. Drop it, so the next turn rebuilds the resident session from senpi's own history.
                if native_compaction_stopped
                    && let Some(session) = options
                        .as_ref()
                        .and_then(|options| options.stream.session_id.as_deref())
                {
                    deps.registry.lock().await.bindings.forget(session);
                }
                let aborted = signal
                    .as_ref()
                    .is_some_and(maho_ai::utils::abort::AbortSignal::aborted);
                mapper.output.stop_reason = if aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                let mut message = crate::stream_guidance::with_account_auth_guidance(
                    &error,
                    attempt_account.as_ref(),
                );
                if let Some(pool_state) = error
                    .downcast_ref::<crate::failover::ClassifiedSdkError>()
                    .and_then(|error| error.pool_state.as_deref())
                {
                    mapper.output.diagnostics.get_or_insert_with(Vec::new).push(
                        maho_ai::utils::diagnostics::AssistantMessageDiagnostic {
                            kind: "claude_sdk_oauth_pool_state".into(),
                            timestamp: (deps.now)(),
                            error: None,
                            details: Some(serde_json::Map::from_iter([
                                ("blockReason".into(), json!(pool_state.block_reason)),
                                (
                                    "soonestUnblockAt".into(),
                                    json!(pool_state.soonest_unblock_at),
                                ),
                                ("limitedModel".into(), json!(pool_state.limited_model)),
                            ])),
                        },
                    );
                }
                if error
                    .downcast_ref::<crate::affinity::AllAccountsBlockedError>()
                    .is_none()
                    && let Some(guidance) = crate::guidance::version_floor_guidance(
                        &message,
                        deps.source,
                        &deps.executable.to_string_lossy(),
                    )
                {
                    message.push('\n');
                    message.push_str(&guidance);
                }
                mapper.output.error_message = Some(message);
                mapper.output.provider_diagnostic =
                    crate::provider_diagnostic::pool_refusal_diagnostic(&error);
                // A local sign-in requirement travels as its own cause, never as rejected credentials
                // (senpi#7214): the client then says `sign_in_required` with the accounts that need it.
                if !aborted
                    && let Some(required) =
                        error.downcast_ref::<crate::sign_in_again::ClaudeSignInRequiredError>()
                {
                    mapper.output.error_cause = Some(required.cause());
                }
                crate::cold_seed_budget::mark_cold_seed_overflow(
                    &mut mapper.output,
                    context_window,
                    cold_seed_attempt,
                    cold_seed_estimate,
                    options
                        .as_ref()
                        .and_then(|options| options.stream.session_id.as_deref()),
                );
                events.push(Event::Error {
                    reason: if aborted {
                        ErrorReason::Aborted
                    } else {
                        ErrorReason::Error
                    },
                    error: mapper.output,
                });
            }
        }
        events.end(None);
    });
    stream
}
