use crate::{host_registry::HostMcpRegistry, service::McpService};
use maho_ext_api::{
    BeforeAgentStartEventResult, EventKind, EventResult, ExtensionApi, ExtensionEvent,
    ExtensionFailure, ExtensionHandlerOptions,
};
use std::sync::Arc;
/// One background attach's outcome, published once it settles (`None` while still running).
type AttachRx = tokio::sync::watch::Receiver<Option<Result<(), String>>>;
/// The session_start lifecycle a re-entrant SessionStart or SessionShutdown shares with the attach task.
/// One mutex serializes task spawns and handle stores with shutdown's closure (so a task spawned after
/// shutdown cannot escape it), and `generation` lets a superseded attach stop before it takes the
/// service instead of being aborted mid-attach (attach_session_with_options' cleanup is not
/// cancellation-safe).
#[derive(Default)]
struct SessionTasks {
    generation: u64,
    closed: bool,
    publisher: Option<tokio::task::AbortHandle>,
    prompt_watcher: Option<tokio::task::AbortHandle>,
}
/// Whether `generation`'s attach is still the live session start (neither superseded nor shut down).
fn session_attach_is_current(tasks: &std::sync::Mutex<SessionTasks>, generation: u64) -> bool {
    let state = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !state.closed && state.generation == generation
}
pub fn register_mcp_lifecycle(
    api: &mut ExtensionApi,
    registry: Arc<HostMcpRegistry>,
    owner: u64,
) -> Arc<tokio::sync::Mutex<McpService>> {
    register_mcp_lifecycle_with_tool_search(api, registry, owner, None)
}
pub fn register_mcp_lifecycle_with_tool_search(
    api: &mut ExtensionApi,
    registry: Arc<HostMcpRegistry>,
    owner: u64,
    tool_search: Option<Arc<tokio::sync::Mutex<maho_ext_tool_search::service::ToolSearchService>>>,
) -> Arc<tokio::sync::Mutex<McpService>> {
    api.register_flag(
        MCP_CONFIG_FLAG,
        maho_ext_api::FlagType::String { default: None },
        Some(
            "Attach MCP servers for this session only from a JSON file ({\"mcpServers\":{...}})"
                .into(),
        ),
    );
    // The published registration snapshot the reveal hooks read: never the service mutex, so an input or a
    // `read` never queues behind an in-flight attach (upstream reads `binding.registration` synchronously).
    let mut mcp = McpService::new(registry, owner);
    // A restricted session role (memory_write/effect_tools denied) loads only the builtin MCP
    // extension's read-only servers, whatever names other configs declare.
    if crate::config::role_restricted(&api.profile.session_context) {
        mcp.restrict_to_builtin_servers();
    }
    mcp.set_session_kind(api.profile.session_kind);
    let skill_access = mcp.skill_reveal_access();
    let mcp_instructions = mcp.mcp_instructions_handle();
    let background_cancel = mcp.background_cancel();
    let service = Arc::new(tokio::sync::Mutex::new(mcp));
    let publish_events = api.events.clone();
    let inventory_service = service.clone();
    let inventory=api.events.on_native::<crate::control_inventory::McpControlInventoryRequest>(crate::control_inventory::MCP_CONTROL_INVENTORY_REQUEST_EVENT,Arc::new(move |request| {
        let sender=request.respond.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let service=inventory_service.clone();
        if let Some(sender)=sender { tokio::spawn(async move { let snapshot=service.lock().await.wire_status_snapshot().await; match serde_json::to_value(snapshot) { Ok(snapshot) => { if sender.send(snapshot).is_err() { /* Requesting connection was disposed. */ } }, Err(error) => maho_ext_api::diagnostic(&format!("MCP inventory serialization failed: {error}")) } }); }
    }));
    let inventory = Arc::new(std::sync::Mutex::new(Some(inventory)));
    let registrar: Arc<dyn crate::tool_registrar::McpToolRegistrar> = Arc::new(
        crate::tool_registrar::SessionMcpToolRegistrar::from_api(api),
    );
    let command_events = publish_events.clone();
    let pending_service = service.clone();
    // upstream `registerMcpCommands(pi, service, () => attachPromise)`: the `/mcp` commands wait for
    // the session_start attach, which runs in the background.
    let latest_attach: Arc<std::sync::Mutex<Option<AttachRx>>> = Arc::default();
    let pending_latest = latest_attach.clone();
    let entry_api = Arc::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    ));
    // Upstream registers prompt commands on the same `pi` the `/mcp` command lives on. `api` cannot move into
    // the session handler, so a second handle publishes through the shared runtime's live-command state, which
    // the runner merges over the loaded set by name (a command this handle does not carry keeps the loaded one).
    let prompt_registered = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    crate::commands::register_mcp_commands(
        api,
        crate::commands::McpCommandHost {
            service: service.clone(),
            pending_attach: Arc::new(move || {
                let service = pending_service.clone();
                let attach = pending_latest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Box::pin(async move {
                    if let Some(rx) = attach {
                        // A failed attach is reported by session_start and the next turn.
                        let _settled = wait_for_attach(rx).await;
                    }
                    let (deferred, deferred_reg) = {
                        let service = service.lock().await;
                        (service.deferred_attach(), service.deferred_registration())
                    };
                    let timeout = std::time::Duration::from_millis(
                        crate::startup_race::MCP_ATTACH_SETTLE_TIMEOUT_MS,
                    );
                    deferred.wait(timeout).await;
                    deferred_reg.wait(timeout).await;
                })
            }),
            append_entry: Some(Arc::new(move |message| {
                if let Err(error) = entry_api.append_entry(
                    crate::commands::MCP_AUTH_ENTRY_TYPE,
                    Some(serde_json::Value::String(message.into())),
                ) {
                    maho_ext_api::diagnostic(&format!("MCP auth notice failed: {}", error.message));
                }
            })),
            after_reconnect: Some(Arc::new(move |snapshot| {
                // A reload can invalidate this runtime while the reconnect awaits; the
                // stale snapshot then has no subscriber and is dropped.
                let _stale = publish_wire_status(&command_events, &snapshot);
            })),
            open_browser: Some(crate::auth::challenge_login::system_browser_opener()),
        },
    );
    // `prompt_api` is created after `/mcp` is registered on the primary handle, so its cloned
    // command set already contains `/mcp`; registering prompt commands on it then publishes the
    // combined list instead of clobbering the `/mcp` command.
    let prompt_api = Arc::new(std::sync::Mutex::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    )));
    // The deferred attach publisher and the prompt re-registration watcher outlive `session_start`;
    // shutdown (which precedes every reload or replacement invalidation) aborts them so the old
    // runtime's work stops with the runtime. The detached session_start attach task is never aborted:
    // a superseded or shut-down generation stops before it takes the service, so an attach already
    // inside `attach_session_with_options` finishes and `dispose()` cleans up behind it.
    let session_tasks: Arc<std::sync::Mutex<SessionTasks>> = Arc::default();
    // Servers already named on stderr in the current text print session, so a later report does not
    // repeat them. Replaced at every SessionStart: a long-lived registration serves many sessions.
    type ReportedServers = Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;
    let reported_session: Arc<std::sync::Mutex<Option<ReportedServers>>> = Arc::default();
    let start_tasks = session_tasks.clone();
    let shutdown_tasks = session_tasks.clone();
    let start = service.clone();
    let start_registrar = registrar.clone();
    let start_search = tool_search.clone();
    let start_events = publish_events.clone();
    let start_prompt_api = prompt_api.clone();
    let start_prompt_registered = prompt_registered.clone();
    // The live binding, so the input hook rebinds presentation without waiting on an attach in flight.
    let binding: Arc<std::sync::Mutex<Option<Arc<crate::service::McpSessionBinding>>>> =
        Arc::default();
    let input_binding = binding.clone();
    // skills-carry-MCP (senpi#8087): one reveal state per execution scope, shared by the `/skill:` input
    // hook, the turn that lists each scope's skills and the `read` hook that recognizes a skill's own file.
    let skill_reveal = Arc::new(crate::skill_reveal::McpSkillReveal::new());
    let input_reveal = skill_reveal.clone();
    let input_access = skill_access.clone();
    api.on(
        EventKind::Input,
        Arc::new(move |event, ctx| {
            let binding = input_binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let reveal = input_reveal.clone();
            let access = input_access.clone();
            Box::pin(async move {
                // Upstream `pi.on("input")`: `service.bindMcpMrtrPresentation(pi, ctx.ui)` on every input.
                if let Some(binding) = binding {
                    binding.bind_presentation(&ctx.ui);
                }
                // Upstream `/^\s*\/skill:([A-Za-z0-9._-]+)/`: loading a skill reveals its MCP tools.
                let loaded = match event {
                    ExtensionEvent::Input(input) => {
                        crate::skill_reveal::skill_invocation_name(&input.text).map(str::to_owned)
                    }
                    _ => None,
                };
                if let Some(name) = loaded {
                    let scope = ctx.session_manager.session_id().to_owned();
                    let published = access
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(published) = published {
                        let targets = reveal.reveal(&scope, &name, &published.searchable);
                        crate::skill_reveal::activate_targets(
                            published.activate.as_ref(),
                            &targets,
                        );
                    }
                }
                Ok(EventResult::None)
            })
        }),
    );
    // Upstream registers the read half as `pi.on("tool_call", ..., { tools: ["read"] })`: reading a listed
    // skill's own SKILL.md reveals that skill, and no other tool call runs this handler at all.
    let read_reveal = skill_reveal.clone();
    let read_access = skill_access.clone();
    api.on_with_options(
        EventKind::ToolCall,
        Arc::new(move |event, ctx| {
            let reveal = read_reveal.clone();
            let access = read_access.clone();
            Box::pin(async move {
                let ExtensionEvent::ToolCall(call) = event else {
                    return Ok(EventResult::None);
                };
                let Some(path) = call.input.get("path").and_then(serde_json::Value::as_str) else {
                    return Ok(EventResult::None);
                };
                let scope = ctx.session_manager.session_id().to_owned();
                let named =
                    crate::skill_reveal::revealed_skills_for_read(&reveal.skills(&scope), path);
                if named.is_empty() {
                    return Ok(EventResult::None);
                }
                let published = access
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let Some(published) = published else {
                    return Ok(EventResult::None);
                };
                for name in named {
                    let targets = reveal.reveal(&scope, &name, &published.searchable);
                    crate::skill_reveal::activate_targets(published.activate.as_ref(), &targets);
                }
                Ok(EventResult::None)
            })
        }),
        ExtensionHandlerOptions {
            tools: Some(&["read"]),
            ..Default::default()
        },
    );
    let start_latest = latest_attach.clone();
    let start_runtime = api.runtime.clone();
    let start_reported = reported_session.clone();
    api.on(
        EventKind::SessionStart,
        Arc::new(move |event, ctx| {
            // index.ts: a sizes-only diagnostic startup skips the built-in MCP attach entirely.
            if matches!(event, ExtensionEvent::SessionStart(start) if start.sizes_only) {
                return Box::pin(async { Ok(EventResult::None) });
            }
            // Read on every attach, so /new, a switch, fork or resume keep the session's servers.
            let mcp_config = session_mcp_config(&start_runtime);
            let start_binding = binding.clone();
            let service_handle = start.clone();
            let registrar = start_registrar.clone();
            let tool_search = start_search.clone();
            let events = start_events.clone();
            // The async block below runs on every SessionStart, so the two prompt handles are cloned here rather
            // than moved out of the `Fn` closure (which could only be consumed once).
            let start_prompt_api = start_prompt_api.clone();
            let start_prompt_registered = start_prompt_registered.clone();
            let latest = start_latest.clone();
            let tasks = start_tasks.clone();
            let generation = {
                let mut state = tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.closed = false;
                state.generation = state.generation.wrapping_add(1);
                state.generation
            };
            // index.ts `void work`: first paint does not wait for the attach; prompt preparation
            // (BeforeAgentStart) and the `/mcp` commands wait for its outcome instead.
            let (attach_tx, attach_rx) = tokio::sync::watch::channel(None);
            *latest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attach_rx);
            let print_text = ctx.mode == maho_ext_api::ExtensionMode::Print;
            let session_reported: ReportedServers = Arc::default();
            *start_reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(session_reported.clone());
            let task_ctx = ctx.clone();
            let task_tasks = tasks.clone();
            tokio::spawn(async move {
                let ctx = task_ctx.clone();
                // A superseded or shut-down attach publishes no outcome: its waiters see the channel
                // close ("ended without a result"), as they did when shutdown aborted the task.
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancelled_flag = cancelled.clone();
                let outcome: Result<(), ExtensionFailure> = async move {
                    let env = maho_support::env_vars().collect();
                    let mut service = service_handle.lock().await;
                    // A newer SessionStart or SessionShutdown superseded this attach while it waited for
                    // the service: stop before touching it. An attach already inside
                    // attach_session_with_options is never aborted mid-await; it finishes here and the
                    // shutdown dispose (or the next attach) then starts from a consistent service.
                    if !session_attach_is_current(&task_tasks, generation) {
                        cancelled_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Ok(());
                    }
                    service.set_elicitation_ui(if ctx.has_ui {
                        Some(ctx.ui.clone())
                    } else {
                        None
                    });
                    service.set_session_mode(ctx.mode);
                    // Upstream `sessionManager: binding.context.sessionManager`: tools registered for
                    // this binding serve only calls from this session.
                    service
                        .session_binding()
                        .bind_session(ctx.session_manager.session_id());
                    // Bind the registration seam once; `attach_session` registers through it
                    // (upstream `attachSession`) and the deferred startup connects re-use it.
                    service.set_policy_notice_event(Arc::new({
                        let events = events.clone();
                        move |notice| {
                            // Notices from a connect that outlived a reload are dropped with the runtime.
                            let _stale = events.try_emit("security_notice", &notice);
                        }
                    }));
                    service.bind_self(Arc::downgrade(&service_handle));
                    service.bind_registration(registrar, tool_search);
                    service
                        .attach_session_with_options(crate::service::McpAttachOptions {
                            cwd: &ctx.cwd,
                            agent_dir: &ctx.agent_dir,
                            env: &env,
                            project_trusted: ctx.is_project_trusted(),
                            declarations: &ctx.registered_mcp_servers,
                            mcp_config: mcp_config.as_ref(),
                        })
                        .await
                        .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                    // Upstream `bindMcpMrtrPresentation(pi, ctx.ui)` after attach: the binding's MRTR presentation.
                    service.bind_mcp_mrtr_presentation(&ctx.ui);
                    *start_binding
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(service.session_binding());
                    // index.ts `attach`: `refreshMcpInstructionsForSession(service)` once the attach settles.
                    service
                        .refresh_mcp_instructions(Some(ctx.session_manager.session_id()))
                        .await;
                    if !session_attach_is_current(&task_tasks, generation) {
                        cancelled_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Ok(());
                    }
                    // Upstream `promptCommands.register()` after attach, then a re-register on every later catalog
                    // generation (`onMcpRegistrationChanged`): a prompt that arrives in a later generation still
                    // becomes a command (senpi#7249). The commands read the service's published prompt snapshot at
                    // invocation time, so they always use the prompt the server offers now.
                    let prompt_live = service.prompt_servers_access();
                    let mut prompt_changes = service.on_registration_changed();
                    let session_prompt_api = start_prompt_api.clone();
                    let session_prompt_registered = start_prompt_registered.clone();
                    drop(service);
                    if let Ok(mut prompt_api) = session_prompt_api.lock() {
                        // `register_command` panics on a stale runtime: a reload invalidated it while this
                        // attach was in flight, so this generation publishes no prompt commands.
                        if prompt_api.runtime.assert_active().is_err() {
                            cancelled_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            return Ok(());
                        }
                        let mut registered = session_prompt_registered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let servers = prompt_live
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let _ = crate::prompts::register_mcp_prompt_commands(
                            &mut prompt_api,
                            &servers,
                            &mut registered,
                            &prompt_live,
                        );
                    }
                    let prompt_watcher_task = tokio::spawn(async move {
                        // `subscribe()` marks the generation this attach published as seen, so this fires only for a
                        // catalog generation that completed later (startup race, list_changed).
                        while prompt_changes.changed().await.is_ok() {
                            // A reload invalidates this runtime while a registration may still fire: `register_command`
                            // panics on a stale runtime, so a generation that arrives after invalidation is dropped.
                            let Ok(mut prompt_api) = session_prompt_api.lock() else {
                                return;
                            };
                            if prompt_api.runtime.assert_active().is_err() {
                                return;
                            }
                            let mut registered = session_prompt_registered
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let servers = prompt_live
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let _ = crate::prompts::register_mcp_prompt_commands(
                                &mut prompt_api,
                                &servers,
                                &mut registered,
                                &prompt_live,
                            );
                        }
                    });
                    // Attach no longer completes inside session_start, so publish the session-owned snapshot on
                    // the bound runner bus once the deferred startup connect settles (pinned
                    // `onWireStatusChanged`); later changes publish via the reconnect/command paths.
                    let publish_service = service_handle.clone();
                    let reported = session_reported.clone();
                    let publisher = tokio::spawn(async move {
                        // PERF-DIVERGENCE(senpi mcp index.ts): upstream awaits attach settle without any lock; this port wrapped the wait in the service Mutex guard, blocking other lockers up to 5s. Now the guard is dropped before awaiting. Output is identical.
                        let (deferred, deferred_reg) = {
                            let service = publish_service.lock().await;
                            (service.deferred_attach(), service.deferred_registration())
                        };
                        let timeout = std::time::Duration::from_millis(
                            crate::startup_race::MCP_ATTACH_SETTLE_TIMEOUT_MS,
                        );
                        deferred.wait(timeout).await;
                        deferred_reg.wait(timeout).await;
                        let service = publish_service.lock().await;
                        if print_text {
                            report_unavailable_servers(&service, &reported).await;
                        }
                        let snapshot = service.wire_status_snapshot().await;
                        // Dropped by design when the runtime went stale before the attach settled.
                        let _stale = publish_wire_status(&events, &snapshot);
                    });
                    // Storing the handles and shutdown's closure share one mutex: a task spawned after
                    // shutdown took the lock is aborted here instead of escaping it.
                    let mut state = task_tasks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state.closed || state.generation != generation {
                        drop(state);
                        publisher.abort();
                        prompt_watcher_task.abort();
                        cancelled_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Ok(());
                    }
                    if let Some(previous) = state.publisher.replace(publisher.abort_handle()) {
                        previous.abort();
                    }
                    if let Some(previous) = state
                        .prompt_watcher
                        .replace(prompt_watcher_task.abort_handle())
                    {
                        previous.abort();
                    }
                    Ok(())
                }
                .await;
                if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let result = match outcome {
                    Ok(()) => Ok(()),
                    Err(failure) => {
                        report_mcp_lifecycle_error(
                            &task_ctx.agent_dir,
                            "mcp.session_start",
                            &failure.message,
                        );
                        Err(failure.message)
                    }
                };
                attach_tx.send_replace(Some(result));
            });
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let shutdown = service.clone();
    let shutdown_reported = reported_session;
    // A finished session's reveal state goes with it (upstream's `WeakMap<object, state>` entry dies with the
    // session object); otherwise a long-lived runtime keeps every session's skills, and a reused id would
    // inherit a loaded mark whose tools this session's registration hid again.
    let shutdown_reveal = skill_reveal.clone();
    api.on(
        EventKind::SessionShutdown,
        Arc::new(move |_, ctx| {
            inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            // Close the generation under the tasks mutex the attach stores its spawns in: a newer
            // attach stops before it takes the service, and an attach inside
            // attach_session_with_options is never aborted mid-await — the dispose below waits for
            // the service lock and cleans up after it.
            {
                let mut state = shutdown_tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.closed = true;
                state.generation = state.generation.wrapping_add(1);
                if let Some(publisher) = state.publisher.take() {
                    publisher.abort();
                }
                if let Some(watcher) = state.prompt_watcher.take() {
                    watcher.abort();
                }
            }
            // A late connect's catalog refresh or registration holds the service lock across a
            // server round trip; the dispose below would otherwise queue behind it.
            background_cancel.cancel_all();
            let service = shutdown.clone();
            let print_text = ctx.mode == maho_ext_api::ExtensionMode::Print;
            let reported = shutdown_reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            shutdown_reveal.forget_scope(ctx.session_manager.session_id());
            Box::pin(async move {
                let mut service = service.lock().await;
                if print_text && let Some(reported) = &reported {
                    report_unavailable_servers(&service, reported).await;
                }
                service
                    .dispose()
                    .await
                    .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                Ok(EventResult::None)
            })
        }),
    );
    // Prompt preparation reuses the in-flight attach, then reads skill declarations on real
    // turns (never previews) before composing the known MCP instructions. Like upstream, it does
    // not wait for connects the startup race backgrounded: their deferred registration publishes
    // the tools for the next provider request and their instructions join the next turn's prompt.
    let before = service.clone();
    let before_events = publish_events.clone();
    let before_reveal = skill_reveal.clone();
    let before_instructions = mcp_instructions;
    let before_latest = latest_attach.clone();
    api.on(
        EventKind::BeforeAgentStart,
        Arc::new(move |event, ctx| {
            let service = before.clone();
            let events = before_events.clone();
            let reveal = before_reveal.clone();
            let instructions = before_instructions.clone();
            let latest = before_latest.clone();
            Box::pin(async move {
                // The error fallback logs after the attach/turn future consumes ctx; keep the log dir.
                let agent_dir = ctx.agent_dir.clone();
                // index.ts `onBeforeAgentStart`: an error (a failed attach or skill attach included)
                // is reported to the MCP log and the turn goes on without the MCP block; a failed
                // attach is not retried, every later turn re-awaits the same rejected outcome.
                let prepared: Result<EventResult, ExtensionFailure> = async move {
                    let ExtensionEvent::BeforeAgentStart(event) = event else {
                        return Ok(EventResult::None);
                    };
                    // Like upstream, prompt preparation does not wait for connects the startup race
                    // backgrounded: their deferred registration publishes the tools for the next provider
                    // request and their instructions join the next turn's prompt.
                    let session_id = ctx.session_manager.session_id().to_owned();
                    // The session_start attach runs in the background; wait for its outcome. The wait is
                    // bounded like the fork's deferred waits. A timeout or failure is propagated here; the
                    // detached attach task keeps running, so a later turn awaits the same outcome instead of
                    // re-attaching. Shutdown cancels a waiting attach without interrupting an in-flight attach.
                    let attach_rx = latest
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(rx) = attach_rx {
                        let outcome: Result<(), String> = match tokio::time::timeout(
                            std::time::Duration::from_millis(
                                crate::startup_race::MCP_ATTACH_SETTLE_TIMEOUT_MS,
                            ),
                            wait_for_attach(rx),
                        )
                        .await
                        {
                            Ok(inner) => inner,
                            Err(_) => Err("MCP attach timed out".to_string()),
                        };
                        outcome.map_err(ExtensionFailure::new)?;
                    }
                    if !event.preview && !event.system_prompt_options.skills.is_empty() {
                        let skills = event
                            .system_prompt_options
                            .skills
                            .iter()
                            .map(|skill| crate::skills::SkillLike {
                                name: skill.name.clone(),
                                file_path: skill.file_path.clone().into(),
                                base_dir: skill.base_dir.clone().into(),
                                scope: Some(
                                    match skill.source_info.scope {
                                        maho_ext_api::SourceScope::Project => "project",
                                        _ => "user",
                                    }
                                    .into(),
                                ),
                                provenance: skill.provenance.as_ref().map(|provenance| {
                                    crate::skills::SkillProvenance {
                                        kind: provenance.kind.clone(),
                                        selected_root: provenance.selected_root.clone().into(),
                                        project_root: provenance
                                            .project_root
                                            .clone()
                                            .map(Into::into),
                                    }
                                }),
                                allowed_set: skill.allowed_set.as_ref().map(|allowed| {
                                    crate::skills::SkillAllowedSet {
                                        roots: allowed
                                            .roots
                                            .iter()
                                            .map(|path| std::path::PathBuf::from(path.as_str()))
                                            .collect(),
                                        files: allowed
                                            .files
                                            .iter()
                                            .map(|path| std::path::PathBuf::from(path.as_str()))
                                            .collect(),
                                        digest: allowed.digest.clone(),
                                    }
                                }),
                            })
                            .collect::<Vec<_>>();
                        // Upstream `skillReveal.startTurn(contextKey(ctx), skills)`: this scope's turn now lists
                        // these skills, so a later read of one of their files can recognize it.
                        let declarations = reveal
                            .start_turn(ctx.session_manager.session_id(), &skills)
                            .await;
                        let mut warnings = declarations.warnings.clone();
                        if !declarations.servers.is_empty() {
                            warnings.extend(
                                service
                                    .lock()
                                    .await
                                    .attach_skill_mcp_servers(&declarations)
                                    .await
                                    .map_err(|error| ExtensionFailure::new(error.to_string()))?,
                            );
                        }
                        publish_skill_warnings(&events, &warnings);
                    }
                    // Upstream `injectMcpInstructions(service, event.systemPrompt, ctx.sessionManager?.getSessionId?.())`
                    // (senpi#8251): only this session's servers contribute. Upstream composes the known instructions:
                    // a registration or tools-changed refresh holding the service lock updates the block for the next
                    // turn instead of gating this request.
                    // PERF-DIVERGENCE(senpi mcp index.ts): upstream always injects the kept block; the port rebuilds it
                    // per turn, so it still does when the lock is free and reads the kept block whenever anything else
                    // holds the lock, once the first rebuild has set it. Before that rebuild the turn waits for the lock.
                    let known = match service.try_lock() {
                        Ok(service) => {
                            Some(service.refresh_mcp_instructions(Some(&session_id)).await)
                        }
                        Err(_) => instructions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .current(Some(&session_id)),
                    };
                    let block = match known {
                        Some(block) => block,
                        None => {
                            service
                                .lock()
                                .await
                                .refresh_mcp_instructions(Some(&session_id))
                                .await
                        }
                    };
                    Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                        system_prompt_parts: None,
                        message: None,
                        system_prompt: crate::instructions::inject_mcp_instructions(
                            &block,
                            &event.system_prompt,
                        ),
                    }))
                }
                .await;
                Ok(prepared.unwrap_or_else(|error| {
                    report_mcp_lifecycle_error(
                        &agent_dir,
                        "mcp.before_agent_start",
                        &error.message,
                    );
                    EventResult::None
                }))
            })
        }),
    );
    service
}
/// The outcome of one background attach, once it settles. A cancelled or superseded attach drops its
/// sender and reports that it ended without a result.
async fn wait_for_attach(mut attach: AttachRx) -> Result<(), String> {
    loop {
        if let Some(result) = attach.borrow().clone() {
            return result;
        }
        if attach.changed().await.is_err() {
            return Err("MCP attach task ended without a result".to_string());
        }
    }
}
/// upstream `wrapAsync("mcp.session_start", ...)` / `reportMcpAsyncError`: a lifecycle failure is
/// written to the MCP service log and a diagnostic, never returned to fail the session dispatch.
fn report_mcp_lifecycle_error(agent_dir: &std::path::Path, scope: &str, message: &str) {
    let data = serde_json::json!({ "name": "Error", "message": message });
    if let Ok(mut logger) = crate::log::McpLogger::new("service", agent_dir, None) {
        let _ = logger.log("error", scope, Some(&data), None);
    }
    maho_ext_api::diagnostic(&format!("MCP {scope}: {message}"));
}
/// A text `-p` run has no `/mcp`, so stderr names each server that could not start, once: when the
/// startup connects have settled, and at the end of the run for one that failed later.
async fn report_unavailable_servers(
    service: &McpService,
    reported: &std::sync::Mutex<std::collections::BTreeSet<String>>,
) {
    for snapshot in service.server_snapshots().await {
        if let Some(line) = crate::status::format_unavailable_server(&snapshot)
            && reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(snapshot.name)
        {
            maho_ext_api::diagnostic(&line);
        }
    }
}

/// The launch flag naming the session's MCP config file (`--mcp-config <path>`).
pub const MCP_CONFIG_FLAG: &str = "mcp-config";

/// The session's `--mcp-config` value, read from the live runtime when an attach starts. A bare flag
/// arrives as a boolean and is kept, so the attach reports it instead of skipping it.
fn session_mcp_config(runtime: &maho_ext_api::ExtensionRuntime) -> Option<maho_ext_api::FlagValue> {
    runtime.get_flag(MCP_CONFIG_FLAG)
}
fn publish_skill_warnings(events: &maho_ext_api::EventBus, warnings: &[String]) {
    for warning in warnings {
        if !warning.starts_with("Project MCP server") {
            maho_ext_api::diagnostic(warning);
        }
        if warning.starts_with("Blocked skill link") {
            events.emit(
                "security_notice",
                &serde_json::json!({
                    "category": "skill-link-blocked", "message": warning,
                }),
            );
        }
    }
}

/// Publish a session-owned MCP wire-status snapshot on the bound extension runner bus, matching
/// the pinned `onWireStatusChanged` producer. Native payload; no JSON round-trip.
///
/// # Errors
/// Returns the stale-runtime failure, without publishing, when the bus belongs to a runtime that a
/// reload or session replacement invalidated: that runtime's subscribers are gone, so the snapshot
/// is dropped by design instead of panicking the background task that produced it.
pub fn publish_wire_status(
    events: &maho_ext_api::EventBus,
    snapshot: &crate::service_types::McpWireStatusSnapshot,
) -> Result<(), ExtensionFailure> {
    let erased: std::sync::Arc<dyn std::any::Any + Send + Sync> =
        std::sync::Arc::new(snapshot.clone());
    events.try_emit_native::<std::sync::Arc<dyn std::any::Any + Send + Sync>>(
        maho_core::agent_session::MCP_WIRE_STATUS_CHANGED_EVENT,
        &erased,
    )
}
/// Crate-level extension factory (upstream `mcpExtension`/`createMcpExtension`).
/// The host builds it with the shared tool-search service and reads the returned
/// service handle to bind the native tool-search gate (`installMcpNativeToolSearchGate`).
pub struct McpExtension {
    pub registry: Arc<HostMcpRegistry>,
    pub owner: u64,
    pub tool_search:
        Option<Arc<tokio::sync::Mutex<maho_ext_tool_search::service::ToolSearchService>>>,
}
impl McpExtension {
    pub fn register_with_service(
        &self,
        api: &mut ExtensionApi,
    ) -> Arc<tokio::sync::Mutex<McpService>> {
        register_mcp_lifecycle_with_tool_search(
            api,
            self.registry.clone(),
            self.owner,
            self.tool_search.clone(),
        )
    }
}
impl maho_ext_api::Extension for McpExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let _ = self.register_with_service(api);
    }
}

#[cfg(test)]
mod security_notice_tests {
    use super::*;

    #[test]
    fn blocked_skill_warnings_publish_only_security_diagnostics() {
        let events = maho_ext_api::EventBus::default();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        let _subscription = events.on(
            "security_notice",
            Arc::new(move |value| {
                sink.lock().unwrap().push(value.clone());
            }),
        );
        publish_skill_warnings(
            &events,
            &[
                "ordinary warning".into(),
                "Blocked skill link fixture".into(),
            ],
        );
        assert_eq!(
            *captured.lock().unwrap(),
            vec![serde_json::json!({
                "category":"skill-link-blocked", "message":"Blocked skill link fixture",
            })]
        );
    }
}
