use crate::todo_types::{TodoAsk, TodoPhase, TodoState};
use crate::tools_todo::TodoAccessors;
use serde_json::Value;
pub struct NativeTodotoolsExtension {
    pub actions: std::sync::Arc<dyn maho_ext_api::ExtensionActions>,
    pub copy_markdown: crate::commands::CopyTodoMarkdown,
    pub widget_sender:
        tokio::sync::mpsc::UnboundedSender<maho_interactive::interactive_extension_ui::UiRequest>,
}
/// `session` is the live session handle from the latest turn's context, not a branch copy: senpi reads
/// `ctx.sessionManager.getBranch()` when the todo tool runs, and `TurnStart` fires before the run's
/// new user prompt is persisted, so a copy taken there misses the request the list is anchored to.
struct NativeTodoAccessors {
    session: std::sync::Mutex<Option<std::sync::Arc<dyn maho_ext_api::SessionManager>>>,
    phases: std::sync::Mutex<Vec<TodoPhase>>,
    ask: std::sync::Mutex<Option<TodoAsk>>,
    surface: std::sync::Mutex<maho_ext_api::PromptSurface>,
    cue_kind: std::sync::Mutex<maho_ext_prompt_preset::contract::HandoffCueKind>,
    ui: std::sync::Mutex<Option<std::sync::Arc<dyn maho_ext_api::ExtensionUi>>>,
    /// Whether a turn is active or background work is live (senpi#7527, ledger rows 243/244). Kept here because the
    /// widget redraws from tool results and session events, not only from the agent events that change it.
    working: std::sync::atomic::AtomicBool,
    widget_sender:
        tokio::sync::mpsc::UnboundedSender<maho_interactive::interactive_extension_ui::UiRequest>,
}
impl crate::tools_todo::TodoAccessors for NativeTodoAccessors {
    fn get_current_phases(&self) -> Vec<TodoPhase> {
        self.phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn set_current_phases(&self, phases: Vec<TodoPhase>) {
        *self
            .phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = phases;
    }
    fn get_current_ask(&self) -> Option<TodoAsk> {
        self.ask
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn set_current_ask(&self, ask: Option<TodoAsk>) {
        *self
            .ask
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ask;
    }
    fn get_current_state(&self) -> TodoState {
        TodoState {
            phases: self.get_current_phases(),
            ask: self.get_current_ask(),
        }
    }
    fn list_ask_entries(&self) -> Vec<Value> {
        let session = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // PERF-DIVERGENCE(senpi todotools/todo-ask.ts): `captureListAsk` scans the whole
        // `getBranch()`; we read only the suffix back to the older of the newest todo state entry
        // and the newest request, which yields the same ask.
        session
            .map(|session| {
                session
                    .get_branch_tail(0, &mut crate::todo_ask::list_ask_tail_stop())
                    .1
                    .into_iter()
                    .map(|entry| entry.data)
                    .collect()
            })
            .unwrap_or_default()
    }
    fn prompt_surface(&self) -> maho_ext_api::PromptSurface {
        *self
            .surface
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn handoff_cue_kind(&self) -> maho_ext_prompt_preset::contract::HandoffCueKind {
        *self
            .cue_kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn sync_widget(
        &self,
        _: &dyn maho_ext_api::ToolContext,
        completed: &[crate::todo_types::TodoCompletionTransition],
    ) -> Result<(), maho_ext_api::ExtensionFailure> {
        if let Some(ui) = self
            .ui
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            ui.set_widget(
                "todo-sidebar",
                crate::todo_widget_component::widget_content(
                    &self
                        .phases
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    completed,
                    self.working.load(std::sync::atomic::Ordering::SeqCst),
                    self.widget_sender.clone(),
                ),
                Default::default(),
            );
        }
        Ok(())
    }
    /// Records whether the session is working and redraws only when the answer flips, so an idle item is never
    /// drawn with the active mark and a redraw never happens for nothing (senpi#7527).
    fn set_working(&self, working: bool, ctx: &dyn maho_ext_api::ToolContext) {
        if self
            .working
            .swap(working, std::sync::atomic::Ordering::SeqCst)
            == working
        {
            return;
        }
        if crate::todo_query::next_actionable_task(&self.get_current_phases()).is_none() {
            return;
        }
        let _ = self.sync_widget(ctx, &[]);
    }
}
impl maho_ext_api::Extension for NativeTodotoolsExtension {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let accessors = std::sync::Arc::new(NativeTodoAccessors {
            session: Default::default(),
            phases: Default::default(),
            ask: Default::default(),
            surface: Default::default(),
            cue_kind: Default::default(),
            ui: Default::default(),
            working: std::sync::atomic::AtomicBool::new(true),
            widget_sender: self.widget_sender.clone(),
        });
        for event in [
            maho_ext_api::EventKind::SessionStart,
            maho_ext_api::EventKind::SessionTree,
        ] {
            let captured = accessors.clone();
            api.on(
                event,
                std::sync::Arc::new(move |_, ctx| {
                    let captured = captured.clone();
                    Box::pin(async move {
                        *captured
                            .ui
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            ctx.has_ui.then(|| ctx.ui.clone());
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
        // senpi#7527 (ledger rows 243/244): the active mark follows the session's own liveness — a turn in flight or
        // background work — never the stored list alone. The herdr pane report folds the same two signals
        // (crates/builtins/maho-ext-herdr/src/reporter.rs: `kind == AgentStart || !ctx.is_idle()`), so both read one
        // liveness answer and a child known only from its task record keeps the item active for both. `is_idle` is
        // what sees that child: a task record leaves the session non-idle after `agent_settled`.
        // Registered before the widget's first resync below, so that resync already reads the current answer.
        for event in [
            maho_ext_api::EventKind::AgentStart,
            maho_ext_api::EventKind::AgentSettled,
        ] {
            let captured = accessors.clone();
            api.on(
                event,
                std::sync::Arc::new(move |_, ctx| {
                    let captured = captured.clone();
                    Box::pin(async move {
                        let working =
                            event == maho_ext_api::EventKind::AgentStart || !ctx.is_idle();
                        captured.set_working(working, ctx);
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
        {
            let captured = accessors.clone();
            api.on(
                maho_ext_api::EventKind::TurnStart,
                std::sync::Arc::new(move |_, ctx| {
                    let captured = captured.clone();
                    Box::pin(async move {
                        *captured
                            .session
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(ctx.session_manager.clone());
                        *captured
                            .surface
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            ctx.get_system_prompt_options().surface;
                        *captured
                            .cue_kind
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            maho_ext_prompt_preset::contract::preset_handoff_cue_kind(
                                maho_ext_prompt_preset::active_preset::resolve_active_preset_name(
                                    ctx, None,
                                ),
                            );
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
        TodotoolsExtension {
            actions: self.actions.clone(),
            accessors: accessors.clone(),
            copy_markdown: self.copy_markdown.clone(),
        }
        .register(api);
        api.on(
            maho_ext_api::EventKind::SessionShutdown,
            std::sync::Arc::new(move |_, ctx| {
                let accessors = accessors.clone();
                Box::pin(async move {
                    if ctx.has_ui {
                        ctx.ui.set_widget("todo-sidebar", None, Default::default());
                    }
                    accessors
                        .ui
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
    }
}
pub struct TodotoolsExtension {
    pub actions: std::sync::Arc<dyn maho_ext_api::ExtensionActions>,
    pub accessors: std::sync::Arc<dyn crate::tools_todo::TodoAccessors>,
    pub copy_markdown: crate::commands::CopyTodoMarkdown,
}
impl maho_ext_api::Extension for TodotoolsExtension {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        register_state_hooks(api, self.actions.clone(), self.accessors.clone());
        register_prompt_hook(api);
        register_first_turn_hooks(api);
        crate::tools_todo::register_todo_tool(api, self.actions.clone(), self.accessors.clone());
        crate::commands::register_todo_command(
            api,
            self.actions.clone(),
            self.accessors.clone(),
            self.copy_markdown.clone(),
        );
    }
}
/// The todo state the current branch ends with. Each state entry replaces the previous state
/// wholesale, so the newest entry that parses is the whole answer.
// PERF-DIVERGENCE(todotools state restore): upstream reconstructs the state from the whole branch;
// this port walks back only to the newest todo entry that parses and materializes only the entries
// `get_latest_state_from_branch_entries` reads (custom todo states, todo/todowrite tool results).
fn latest_todo_state(session_manager: &dyn maho_ext_api::SessionManager) -> TodoState {
    let tail = session_manager.get_branch_tail_where(
        &crate::todo_storage::is_todo_state_entry,
        &mut |data: &Value| {
            let payload = if data.get("type").and_then(Value::as_str) == Some("custom") {
                data.get("data")
            } else {
                data.get("message")
                    .and_then(|message| message.get("details"))
            };
            payload
                .and_then(crate::todo_storage::read_todo_state_payload)
                .is_some()
        },
    );
    let entries = tail.into_iter().map(|entry| entry.data).collect::<Vec<_>>();
    crate::todo_storage::get_latest_state_from_branch_entries(&entries)
}
pub fn register_state_hooks(
    api: &mut maho_ext_api::ExtensionApi,
    actions: std::sync::Arc<dyn maho_ext_api::ExtensionActions>,
    accessors: std::sync::Arc<dyn crate::tools_todo::TodoAccessors>,
) {
    for event in [
        maho_ext_api::EventKind::SessionStart,
        maho_ext_api::EventKind::SessionTree,
    ] {
        let accessors = accessors.clone();
        api.on(
            event,
            std::sync::Arc::new(move |_event, ctx| {
                let accessors = accessors.clone();
                Box::pin(async move {
                    let state = latest_todo_state(ctx.session_manager.as_ref());
                    accessors.set_current_phases(state.phases);
                    accessors.set_current_ask(state.ask);
                    accessors.sync_widget(ctx, &[])?;
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
    }
    api.on(
        maho_ext_api::EventKind::MessageEnd,
        std::sync::Arc::new(move |event, ctx| {
            let actions = actions.clone();
            let accessors = accessors.clone();
            Box::pin(async move {
                // Only assistant messages can carry todo tool calls; skip serializing the rest.
                if let maho_ext_api::ExtensionEvent::MessageEnd { message } = event
                    && message.as_assistant().is_some()
                {
                    let message = serde_json::to_value(message)
                        .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
                    for phases in native_todo_updates(&message) {
                        accessors.set_current_phases(phases.clone());
                        // `...(ask ? { ask } : {})`: an absent ask is omitted, not written as null.
                        let mut entry = serde_json::json!({"schema":"v2","phases":phases});
                        if let Some(ask) = accessors.get_current_ask() {
                            entry["ask"] = serde_json::json!(ask);
                        }
                        actions
                            .append_entry(crate::todo_types::TODO_STATE_ENTRY_TYPE, Some(entry))?;
                        accessors.sync_widget(ctx, &[])?;
                    }
                }
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
}
pub fn register_prompt_hook(api: &mut maho_ext_api::ExtensionApi) {
    api.on_with_options(
        maho_ext_api::EventKind::BeforeAgentStart,
        std::sync::Arc::new(|event, ctx| {
            Box::pin(async move { Ok(prompt_hook_result_with_context(event, Some(ctx))) })
        }),
        maho_ext_api::ExtensionHandlerOptions {
            preview_safe: true,
            policy_safe: true,
            ..Default::default()
        },
    );
}
/// senpi `pendingForce`: armed by the first-turn opener, cleared when that run's first assistant
/// message lands or the run ends. `offered_tools` is the latest provider request's tool count, so a
/// text-only reply is read against the request that actually produced it.
#[derive(Clone, Copy)]
struct PendingForce {
    force_named: bool,
    logged: bool,
    offered_tools: Option<usize>,
}
pub fn register_first_turn_hooks(api: &mut maho_ext_api::ExtensionApi) {
    let pending = std::sync::Arc::new(std::sync::Mutex::new(None::<PendingForce>));
    let runtime = api.runtime.clone();
    {
        let pending = pending.clone();
        api.on_with_options(
            maho_ext_api::EventKind::BeforeAgentStart,
            std::sync::Arc::new(move |event, ctx| {
                let pending = pending.clone();
                let runtime = runtime.clone();
                Box::pin(async move {
                    let maho_ext_api::ExtensionEvent::BeforeAgentStart(event) = event else {
                        return Ok(maho_ext_api::EventResult::None);
                    };
                    if event.preview {
                        return Ok(maho_ext_api::EventResult::None);
                    }
                    // PERF-DIVERGENCE(senpi todotools first-turn): upstream builds the full branch and reads settings before checking the cheap arming gates; we return early on the trigger and mode gates that `should_arm_first_turn` would reject anyway, skipping the O(history) copy and settings read. The result is identical.
                    if (event.trigger != "prompt" && event.trigger != "delivery")
                        || matches!(
                            ctx.mode,
                            maho_ext_api::ExtensionMode::Print | maho_ext_api::ExtensionMode::Json
                        )
                    {
                        return Ok(maho_ext_api::EventResult::None);
                    }
                    let (_, tail) = ctx.session_manager.get_branch_tail(0, &mut |data: &Value| {
                        crate::first_turn::is_request_entry(data)
                    });
                    let branch = tail.into_iter().map(|entry| entry.data).collect::<Vec<_>>();
                    let home = std::env::var("HOME")
                        .or_else(|_| std::env::var("USERPROFILE"))
                        .unwrap_or_default();
                    let preset = maho_ext_prompt_preset::active_preset::resolve_active_preset_name(
                        ctx, None,
                    );
                    let setting = maho_core::settings_snapshot::load_settings_snapshot(
                        &ctx.cwd.to_string_lossy(),
                        &ctx.agent_dir.to_string_lossy(),
                        &home,
                        ctx.is_project_trusted(),
                    )
                    .get_todo_first_turn_plan_with_fallback(
                        maho_ext_prompt_preset::contract::preset_first_turn_plan_default(preset),
                    );
                    let todo_active = runtime
                        .session_actions()
                        .and_then(|actions| actions.get_active_tools())
                        .is_ok_and(|tools| tools.iter().any(|tool| tool == "todo"));
                    let armed = crate::first_turn::should_arm_first_turn(
                        &crate::first_turn::FirstTurnInput {
                            preview: event.preview,
                            trigger: &event.trigger,
                            prompt: &event.prompt,
                            branch_entries: &branch,
                            todo_active,
                            setting,
                            mode: ctx.mode,
                        },
                    );
                    if !armed {
                        return Ok(maho_ext_api::EventResult::None);
                    }
                    *pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PendingForce {
                        force_named: setting == "force",
                        logged: false,
                        offered_tools: None,
                    });
                    Ok(maho_ext_api::EventResult::BeforeAgentStart(
                        maho_ext_api::BeforeAgentStartEventResult {
                            system_prompt_parts: None,
                            system_prompt: None,
                            message: Some(maho_ext_api::CustomMessage {
                                custom_type: crate::first_turn::FIRST_TURN_CUSTOM_TYPE.into(),
                                content: vec![maho_ext_api::ToolContent::text(
                                    crate::first_turn::FIRST_TURN_REMINDER,
                                )],
                                display: false,
                                details: None,
                            }),
                        },
                    ))
                })
            }),
            maho_ext_api::ExtensionHandlerOptions {
                preview_safe: true,
                policy_safe: true,
                ..Default::default()
            },
        );
    }
    {
        let pending = pending.clone();
        api.on(
            maho_ext_api::EventKind::BeforeProviderRequest,
            std::sync::Arc::new(move |event, ctx| {
                let pending = pending.clone();
                Box::pin(async move {
                    let maho_ext_api::ExtensionEvent::BeforeProviderRequest {
                        payload, model, ..
                    } = event
                    else {
                        return Ok(maho_ext_api::EventResult::None);
                    };
                    let Some((force_named, logged)) = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .map(|force| (force.force_named, force.logged))
                    else {
                        return Ok(maho_ext_api::EventResult::None);
                    };
                    let forced = force_named
                        .then(|| {
                            crate::first_turn::with_forced_todo_choice(
                                payload,
                                model.as_ref().or(ctx.model.as_ref()),
                            )
                        })
                        .flatten();
                    // oh-my-openagent#14017: record how many tools the request offered, so a text-only
                    // reply can be read against what was actually available. A retry before the first
                    // assistant message replaces the count; the mode is logged only once.
                    let offered_tools = crate::first_turn::offered_tool_count(
                        payload,
                        model
                            .as_ref()
                            .or(ctx.model.as_ref())
                            .map(|model| model.api.as_str()),
                    );
                    if let Some(slot) = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_mut()
                    {
                        slot.logged = true;
                        slot.offered_tools = offered_tools;
                    }
                    if !logged {
                        let data = serde_json::Map::from_iter([(
                            "mode".to_owned(),
                            Value::from(if forced.is_some() {
                                "forced"
                            } else {
                                "reminder-only"
                            }),
                        )]);
                        maho_core::session_log::SessionLogger::create(
                            Some(&ctx.agent_dir.to_string_lossy()),
                            Default::default(),
                        )
                        .info("todo_first_turn", Some(&data));
                    }
                    Ok(forced.map_or(
                        maho_ext_api::EventResult::None,
                        maho_ext_api::EventResult::ProviderPayload,
                    ))
                })
            }),
        );
    }
    for event in [
        maho_ext_api::EventKind::SessionStart,
        maho_ext_api::EventKind::SessionTree,
        maho_ext_api::EventKind::AgentEnd,
        maho_ext_api::EventKind::SessionAbort,
        maho_ext_api::EventKind::SessionShutdown,
        maho_ext_api::EventKind::MessageEnd,
    ] {
        let pending = pending.clone();
        api.on(
            event,
            std::sync::Arc::new(move |event, ctx| {
                let pending = pending.clone();
                Box::pin(async move {
                    // oh-my-openagent#14017: a first reply that is text alone records the offered tool count,
                    // so the question "did planning read as a gate?" has the number the model was given.
                    // A non-assistant MessageEnd leaves the opener armed, as before.
                    let text_only = match &event {
                        maho_ext_api::ExtensionEvent::MessageEnd { message } => {
                            let Some(assistant) = message.as_assistant() else {
                                return Ok(maho_ext_api::EventResult::None);
                            };
                            crate::first_turn::is_text_only_reply(assistant)
                        }
                        _ => false,
                    };
                    let armed = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(force) = armed
                        && force.logged
                        && text_only
                    {
                        let mut data = serde_json::Map::new();
                        data.insert("kind".to_owned(), Value::from("offered_tools"));
                        if let Some(count) = force.offered_tools {
                            data.insert("count".to_owned(), Value::from(count));
                        }
                        maho_core::session_log::SessionLogger::create(
                            Some(&ctx.agent_dir.to_string_lossy()),
                            Default::default(),
                        )
                        .info("todo_first_turn_text_only", Some(&data));
                    }
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
    }
}
#[cfg(test)]
fn prompt_hook_result(event: &maho_ext_api::ExtensionEvent) -> maho_ext_api::EventResult {
    prompt_hook_result_with_context(event, None)
}

pub fn prompt_hook_result_with_context(
    event: &maho_ext_api::ExtensionEvent,
    ctx: Option<&maho_ext_api::ExtensionContext>,
) -> maho_ext_api::EventResult {
    match event {
        maho_ext_api::ExtensionEvent::BeforeAgentStart(event) => {
            let preset = ctx.and_then(|ctx| {
                maho_ext_prompt_preset::active_preset::resolve_active_preset_name(ctx, None)
            });
            let section = if maho_ext_prompt_preset::contract::preset_shared_sections(preset)
                == maho_core::dynamic_prompt::SharedSections::Full
            {
                crate::prompt::FULL_TASK_MANAGEMENT_SECTION
            } else {
                crate::prompt::TASK_MANAGEMENT_SECTION
            };
            let system_prompt = if maho_ext_prompt_preset::contract::preset_owns_todo_rules(preset)
            {
                event.system_prompt.clone()
            } else {
                format!("{}\n{}", event.system_prompt, section)
            };
            maho_ext_api::EventResult::BeforeAgentStart(maho_ext_api::BeforeAgentStartEventResult {
                system_prompt_parts: None,
                system_prompt: Some(system_prompt),
                message: None,
            })
        }
        _ => maho_ext_api::EventResult::None,
    }
}
pub fn native_todo_updates(message: &Value) -> Vec<Vec<TodoPhase>> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return vec![];
    }
    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return vec![];
    };
    content
        .iter()
        .filter(|block| {
            block.get("type").and_then(Value::as_str) == Some("toolCall")
                && block.get("name").and_then(Value::as_str) == Some("todo")
        })
        .filter(|block| {
            !block
                .get("arguments")
                .and_then(|arguments| arguments.get("op"))
                .is_some_and(js_truthy)
        })
        .filter_map(|block| {
            crate::native_todo_mirror::phases_from_cursor_todos(
                block.get("arguments")?.get("todos")?,
            )
        })
        .collect()
}
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompt_hook_registers_only_before_agent_start() {
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                "todotools",
                std::path::PathBuf::new(),
                Default::default(),
            ),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        register_prompt_hook(&mut api);
        assert_eq!(api.registered.handlers.len(), 1);
        assert_eq!(
            api.registered.handlers[&maho_ext_api::EventKind::BeforeAgentStart].len(),
            1
        );
    }
    #[test]
    fn prompt_hook_preserves_host_prompt_and_appends_shipped_section() {
        let event =
            maho_ext_api::ExtensionEvent::BeforeAgentStart(maho_ext_api::BeforeAgentStartEvent {
                prompt: "work".into(),
                images: None,
                system_prompt: "host prompt".into(),
                trigger: "prompt".into(),
                preview: false,
                system_prompt_options: maho_ext_api::BuildSystemPromptOptions {
                    cwd: Default::default(),
                    custom_prompt: None,
                    append_system_prompt: None,
                    tools: vec![],
                    tool_snippets: Default::default(),
                    prompt_guidelines: vec![],
                    skills: vec![],
                    context_files: vec![],
                    surface: Default::default(),
                },
            });
        match prompt_hook_result(&event) {
            maho_ext_api::EventResult::BeforeAgentStart(result) => {
                assert_eq!(
                    result.system_prompt.unwrap(),
                    format!("host prompt\n{}", crate::prompt::TASK_MANAGEMENT_SECTION)
                );
                assert!(result.message.is_none());
            }
            _ => panic!("expected prompt transformation"),
        }
        assert!(matches!(
            prompt_hook_result(&maho_ext_api::ExtensionEvent::SessionAbort {
                abort_source: None,
                abort_cause: None,
            }),
            maho_ext_api::EventResult::None
        ));
    }
    #[test]
    fn native_updates_skip_explicit_ops_and_nonassistant_messages() {
        let message = serde_json::json!({"role":"assistant","content":[{"type":"toolCall","name":"todo","arguments":{"todos":[]}},{"type":"toolCall","name":"todo","arguments":{"op":"view","todos":[]}}]});
        assert_eq!(native_todo_updates(&message), vec![vec![]]);
        assert!(
            native_todo_updates(&serde_json::json!({"role":"user","content":message["content"]}))
                .is_empty()
        );
    }
    struct LiveBranch(std::sync::Mutex<Vec<maho_ext_api::SessionEntry>>);
    impl maho_ext_api::ToolSessionManager for LiveBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for LiveBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.get_branch()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.lock().unwrap().clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    fn session_entry(id: &str, kind: &str, data: Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: id.into(),
            parent_id: None,
            timestamp: String::new(),
            kind: kind.into(),
            data,
        }
    }
    fn user_entry(id: &str, text: &str) -> maho_ext_api::SessionEntry {
        session_entry(
            id,
            "message",
            serde_json::json!({"type":"message","id":id,"message":{"role":"user","content":text}}),
        )
    }
    #[test]
    fn list_ask_sees_the_prompt_persisted_after_turn_start() {
        use crate::tools_todo::TodoAccessors;
        // Given: a todo state already exists and the accessor holds the session from TurnStart, before the new prompt lands.
        let state = session_entry(
            "t1",
            "custom",
            serde_json::json!({"type":"custom","customType":crate::todo_types::TODO_STATE_ENTRY_TYPE,"data":{"schema":"v2","phases":[]}}),
        );
        let session = std::sync::Arc::new(LiveBranch(std::sync::Mutex::new(vec![
            user_entry("m1", "Earlier request"),
            state,
        ])));
        let accessors = NativeTodoAccessors {
            session: std::sync::Mutex::new(Some(session.clone())),
            phases: Default::default(),
            ask: Default::default(),
            surface: Default::default(),
            cue_kind: Default::default(),
            ui: Default::default(),
            working: Default::default(),
            widget_sender: tokio::sync::mpsc::unbounded_channel().0,
        };
        // When: the run's prompt is persisted after TurnStart and the todo tool then creates a list.
        session
            .0
            .lock()
            .unwrap()
            .push(user_entry("m2", "Current request"));
        let ask =
            crate::todo_storage::capture_list_ask(&accessors.list_ask_entries(), None).unwrap();
        // Then: the Ask anchors to the current request, not the previous one.
        assert_eq!(
            (ask.entry_id.as_str(), ask.text.as_str()),
            ("m2", "Current request")
        );
    }
    #[test]
    fn list_ask_entries_reach_back_to_a_request_older_than_the_newest_state() {
        use crate::tools_todo::TodoAccessors;
        // Given: a request, then two todo states and a tool reply with no newer request.
        let state = |id: &str| {
            session_entry(
                id,
                "custom",
                serde_json::json!({"type":"custom","customType":crate::todo_types::TODO_STATE_ENTRY_TYPE,"data":{"schema":"v2","phases":[]}}),
            )
        };
        let session = std::sync::Arc::new(LiveBranch(std::sync::Mutex::new(vec![
            user_entry("m0", "Older request"),
            state("t1"),
            user_entry("m1", "Current request"),
            state("t2"),
            session_entry(
                "a1",
                "message",
                serde_json::json!({"type":"message","id":"a1","message":{"role":"assistant","content":[]}}),
            ),
        ])));
        let accessors = NativeTodoAccessors {
            session: std::sync::Mutex::new(Some(session.clone())),
            phases: Default::default(),
            ask: Default::default(),
            surface: Default::default(),
            cue_kind: Default::default(),
            ui: Default::default(),
            working: Default::default(),
            widget_sender: tokio::sync::mpsc::unbounded_channel().0,
        };
        // When: the todo tool reads the entries for a new list.
        let entries = accessors.list_ask_entries();
        // Then: they start at the newest request and anchor the same ask as the whole branch.
        assert_eq!(entries[0]["id"], "m1");
        let whole = maho_ext_api::SessionManager::get_branch(session.as_ref())
            .into_iter()
            .map(|entry| entry.data)
            .collect::<Vec<_>>();
        let captured = |entries: &[Value]| {
            crate::todo_ask::capture_list_ask(entries, 1).map(|ask| (ask.entry_id, ask.text))
        };
        assert_eq!(captured(&entries), captured(&whole));
        assert_eq!(
            captured(&entries),
            Some(("m1".into(), "Current request".into()))
        );
    }
    #[test]
    fn latest_todo_state_matches_the_unfiltered_tail_read() {
        // The read before the filtered tail: every entry back to the newest parsing todo entry.
        fn unfiltered(session: &LiveBranch) -> TodoState {
            let (_, tail) =
                maho_ext_api::SessionManager::get_branch_tail(session, 0, &mut |data: &Value| {
                    let payload = match data.get("type").and_then(Value::as_str) {
                        Some("custom") => {
                            if data.get("customType").and_then(Value::as_str)
                                == Some(crate::todo_types::TODO_STATE_ENTRY_TYPE)
                            {
                                data.get("data")
                            } else {
                                None
                            }
                        }
                        Some("message") => data
                            .get("message")
                            .filter(|message| {
                                message.get("role").and_then(Value::as_str) == Some("toolResult")
                                    && matches!(
                                        message.get("toolName").and_then(Value::as_str),
                                        Some("todo" | "todowrite")
                                    )
                            })
                            .and_then(|message| message.get("details")),
                        _ => None,
                    };
                    payload
                        .and_then(crate::todo_storage::read_todo_state_payload)
                        .is_some()
                });
            let entries = tail.into_iter().map(|entry| entry.data).collect::<Vec<_>>();
            crate::todo_storage::get_latest_state_from_branch_entries(&entries)
        }
        let phases =
            |name: &str| serde_json::json!({"schema":"v2","phases":[{"name":name,"tasks":[]}]});
        let todo_type = crate::todo_types::TODO_STATE_ENTRY_TYPE;
        let all = [
            user_entry("m0", "request"),
            session_entry(
                "c0",
                "custom",
                serde_json::json!({"type":"custom","customType":todo_type,"data":phases("Custom")}),
            ),
            session_entry(
                "r0",
                "message",
                serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todo","details":phases("Todo")}}),
            ),
            session_entry(
                "r1",
                "message",
                serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"read","details":phases("Read")}}),
            ),
            session_entry(
                "cm",
                "custom_message",
                serde_json::json!({"type":"custom_message","customType":todo_type,"data":phases("Message")}),
            ),
            session_entry(
                "r2",
                "message",
                serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todowrite","details":{"schema":"bogus"}}}),
            ),
            session_entry(
                "c1",
                "custom",
                serde_json::json!({"type":"custom","customType":"other","data":phases("Other")}),
            ),
            user_entry("m1", "next"),
        ];
        for end in 0..=all.len() {
            for start in 0..=end {
                let session = LiveBranch(std::sync::Mutex::new(all[start..end].to_vec()));
                assert_eq!(latest_todo_state(&session), unfiltered(&session));
            }
        }
        let session = LiveBranch(std::sync::Mutex::new(all.to_vec()));
        assert_eq!(latest_todo_state(&session).phases[0].name, "Todo");
    }
    #[test]
    fn empty_op_is_not_an_explicit_operation() {
        assert_eq!(
            native_todo_updates(
                &serde_json::json!({"role":"assistant","content":[{"type":"toolCall","name":"todo","arguments":{"op":"","todos":[]}}]})
            ),
            vec![vec![]]
        );
    }
    mod first_turn_hooks {
        use super::*;
        struct Ui;
        impl maho_ext_api::ExtensionUi for Ui {
            fn select<'a>(
                &'a self,
                _: &'a str,
                _: &'a [String],
                _: maho_ext_api::ExtensionUiDialogOptions,
            ) -> maho_ext_api::UiFuture<'a, Option<String>> {
                Box::pin(async { None })
            }
            fn confirm<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
                _: maho_ext_api::ExtensionUiDialogOptions,
            ) -> maho_ext_api::UiFuture<'a, bool> {
                Box::pin(async { false })
            }
            fn input<'a>(
                &'a self,
                _: &'a str,
                _: Option<&'a str>,
                _: maho_ext_api::ExtensionUiDialogOptions,
            ) -> maho_ext_api::UiFuture<'a, Option<String>> {
                Box::pin(async { None })
            }
            fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
            fn set_status(&self, _: &str, _: Option<&str>) {}
            fn set_widget(
                &self,
                _: &str,
                _: Option<maho_ext_api::WidgetContent>,
                _: maho_ext_api::ExtensionWidgetOptions,
            ) {
            }
            fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
            fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
            fn set_title(&self, _: &str) {}
            fn paste_to_editor(&self, _: &str) {}
            fn set_editor_text(&self, _: &str) {}
            fn get_editor_text(&self) -> String {
                String::new()
            }
            fn custom(
                &self,
                _: maho_ext_api::ComponentFactory,
                _: maho_ext_api::CustomUiOptions,
            ) -> maho_ext_api::ExtensionFuture<'_, Value> {
                Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("unused")) })
            }
            fn theme(&self) -> maho_ext_api::Theme {
                maho_ext_api::Theme::default()
            }
        }
        struct Registry;
        impl maho_ext_api::ModelRegistry for Registry {
            fn get_all(&self) -> Vec<maho_ext_api::Model> {
                Vec::new()
            }
            fn get_available(&self) -> Vec<maho_ext_api::Model> {
                Vec::new()
            }
            fn find(&self, _: &str, _: &str) -> Option<maho_ext_api::Model> {
                None
            }
            fn has_configured_auth(&self, _: &maho_ext_api::Model) -> bool {
                false
            }
            fn get_api_key_for_provider<'a>(
                &'a self,
                _: &'a str,
            ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
                Box::pin(async { Ok(None) })
            }
        }
        struct ActiveTools;
        impl maho_ext_api::ExtensionSessionActions for ActiveTools {
            fn set_session_name(&self, _: &str) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn get_session_name(&self) -> Result<Option<String>, maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn set_label(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn execute_tool<'a>(
                &'a self,
                name: &'a str,
                _: Value,
                _: maho_ext_api::ExecuteToolOptions,
            ) -> maho_ext_api::ExecuteToolFuture<'a> {
                Box::pin(async move {
                    Err(maho_ext_api::ExecuteToolError {
                        code: maho_ext_api::ExecuteToolErrorCode::UnknownTool,
                        tool_name: name.into(),
                        message: "unused".into(),
                        active_tools: vec![],
                    })
                })
            }
            fn get_active_tools(&self) -> Result<Vec<String>, maho_ext_api::ExtensionFailure> {
                Ok(vec!["read".into(), "todo".into()])
            }
            fn set_active_tools(
                &self,
                _: Vec<String>,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn refresh_tools(&self) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn register_removed_tool_hint(
                &self,
                _: &str,
                _: &str,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn register_lazy_tool_activator(
                &self,
                _: maho_ext_api::LazyToolActivator,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn get_commands(
                &self,
            ) -> Result<Vec<maho_ext_api::SlashCommandInfo>, maho_ext_api::ExtensionFailure>
            {
                Err("unused".into())
            }
            fn set_model(&self, _: maho_ext_api::Model) -> maho_ext_api::ExtensionFuture<'_, bool> {
                Box::pin(async { Err("unused".into()) })
            }
            fn get_thinking_level(
                &self,
            ) -> Result<maho_ext_api::ThinkingLevel, maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn set_thinking_level(
                &self,
                _: maho_ext_api::ThinkingLevel,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn set_session_model(
                &self,
                _: maho_ext_api::Model,
            ) -> maho_ext_api::ExtensionFuture<'_, bool> {
                Box::pin(async { Err("unused".into()) })
            }
            fn set_session_thinking_level(
                &self,
                _: maho_ext_api::ThinkingLevel,
            ) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn set_session_fast_mode(&self, _: bool) -> Result<(), maho_ext_api::ExtensionFailure> {
                Err("unused".into())
            }
            fn exec<'a>(
                &'a self,
                _: &'a str,
                _: &'a [String],
                _: &'a std::path::Path,
                _: maho_ext_api::ExecOptions,
            ) -> maho_ext_api::ExtensionFuture<'a, maho_ext_api::ExecResult> {
                Box::pin(async { Err("unused".into()) })
            }
        }
        fn context(agent_dir: &std::path::Path) -> maho_ext_api::ExtensionContext {
            maho_ext_api::ExtensionContext {
                ui: std::sync::Arc::new(Ui),
                mode: maho_ext_api::ExtensionMode::Tui,
                has_ui: true,
                cwd: agent_dir.to_path_buf(),
                agent_dir: agent_dir.to_path_buf(),
                session_manager: std::sync::Arc::new(LiveBranch(Default::default())),
                model_registry: std::sync::Arc::new(Registry),
                model: None,
                thinking_level: None,
                service_tier: None,
                effective_service_tier: None,
                scoped_models: Vec::new(),
                goal_store_file: None,
                loaded_extension_paths: Vec::new(),
                signal: None,
                steering_signal: None,
                is_idle_fn: std::sync::Arc::new(|| true),
                wait_for_idle_fn: std::sync::Arc::new(|| Box::pin(async {})),
                is_project_trusted_fn: std::sync::Arc::new(|| true),
                is_compacting_fn: std::sync::Arc::new(|| false),
                get_system_prompt_fn: std::sync::Arc::new(String::new),
                get_system_prompt_options_fn: std::sync::Arc::new(
                    maho_ext_api::BuildSystemPromptOptions::default,
                ),
                registered_mcp_servers: Vec::new(),
                update_tool_hook_status: None,
                idle_coordinator: None,
                logger: None,
                defer_macrotask: None,
                compaction_signal: Default::default(),
            }
        }
        fn api() -> maho_ext_api::ExtensionApi {
            let mut api = maho_ext_api::ExtensionApi::new(
                maho_ext_api::LoadedExtension::new(
                    "todotools",
                    std::path::PathBuf::new(),
                    Default::default(),
                ),
                Default::default(),
                Default::default(),
                Default::default(),
            );
            api.runtime
                .bind_session_actions(std::sync::Arc::new(ActiveTools));
            register_first_turn_hooks(&mut api);
            api
        }
        fn model(api: &str) -> maho_ext_api::Model {
            serde_json::from_value(serde_json::json!({
                "id":"m","name":"m","api":api,"provider":"p","baseUrl":"",
                "reasoning":false,"input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "contextWindow":1,"maxTokens":1
            }))
            .unwrap_or_else(|error| panic!("model fixture: {error}"))
        }
        fn assistant(stop_reason: &str, content: Value) -> maho_ext_api::AgentMessage {
            let message: maho_ai::types::AssistantMessage = serde_json::from_value(
                serde_json::json!({
                    "content": content,
                    "api": "faux",
                    "provider": "faux",
                    "model": "faux",
                    "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
                    "stopReason": stop_reason,
                    "timestamp": 0,
                }),
            )
            .unwrap_or_else(|error| panic!("assistant fixture: {error}"));
            maho_ext_api::AgentMessage::Llm(maho_ext_api::Message::Assistant(std::sync::Arc::new(
                message,
            )))
        }
        fn user() -> maho_ext_api::AgentMessage {
            maho_ext_api::AgentMessage::Llm(maho_ext_api::Message::User(
                maho_ext_api::UserMessage {
                    content: maho_ai::types::UserContent::Text("fix the parser".into()),
                    timestamp: 0,
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                },
            ))
        }
        async fn arm(api: &maho_ext_api::ExtensionApi, ctx: &maho_ext_api::ExtensionContext) {
            let mut event = maho_ext_api::ExtensionEvent::BeforeAgentStart(
                maho_ext_api::BeforeAgentStartEvent {
                    prompt: "fix the parser".into(),
                    trigger: "prompt".into(),
                    preview: false,
                    images: None,
                    system_prompt: String::new(),
                    system_prompt_options: Default::default(),
                },
            );
            let result = (api.registered.handlers[&maho_ext_api::EventKind::BeforeAgentStart][0])(
                &mut event, ctx,
            )
            .await
            .unwrap_or_else(|error| panic!("first-turn arm: {error}"));
            assert!(matches!(
                result,
                maho_ext_api::EventResult::BeforeAgentStart(
                    maho_ext_api::BeforeAgentStartEventResult {
                        message: Some(_),
                        ..
                    }
                )
            ));
        }
        async fn provider_request(
            api: &maho_ext_api::ExtensionApi,
            ctx: &maho_ext_api::ExtensionContext,
            payload: Value,
            model: maho_ext_api::Model,
        ) {
            let mut event = maho_ext_api::ExtensionEvent::BeforeProviderRequest {
                payload,
                model: Some(model),
                headers: None,
            };
            (api.registered.handlers[&maho_ext_api::EventKind::BeforeProviderRequest][0])(
                &mut event, ctx,
            )
            .await
            .unwrap_or_else(|error| panic!("provider request: {error}"));
        }
        async fn message_end(
            api: &maho_ext_api::ExtensionApi,
            ctx: &maho_ext_api::ExtensionContext,
            message: maho_ext_api::AgentMessage,
        ) {
            let mut event = maho_ext_api::ExtensionEvent::MessageEnd { message };
            (api.registered.handlers[&maho_ext_api::EventKind::MessageEnd][0])(&mut event, ctx)
                .await
                .unwrap_or_else(|error| panic!("message end: {error}"));
        }
        fn log_events(dir: &std::path::Path, event: &str) -> Vec<Value> {
            let Ok(text) = std::fs::read_to_string(dir.join("logs").join("session.log")) else {
                return Vec::new();
            };
            text.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|entry| entry.get("event").and_then(Value::as_str) == Some(event))
                .collect()
        }
        #[tokio::test]
        async fn a_text_only_first_reply_logs_the_offered_tool_count() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            assert_eq!(log_events(dir.path(), "todo_first_turn").len(), 1);
            let text_only = log_events(dir.path(), "todo_first_turn_text_only");
            assert_eq!(text_only.len(), 1);
            assert_eq!(text_only[0]["kind"], Value::from("offered_tools"));
            assert_eq!(text_only[0]["count"], Value::from(2));
        }
        #[tokio::test]
        async fn the_offered_count_follows_a_nested_wire_tool_list() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"model":"m","contents":[],"config":{"tools":[{"functionDeclarations":[{"name":"todo"},{"name":"read"},{"name":"bash"}]}]}}),
                model("google-generative-ai"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            let text_only = log_events(dir.path(), "todo_first_turn_text_only");
            assert_eq!(text_only.len(), 1);
            assert_eq!(text_only[0]["count"], Value::from(3));
        }
        #[tokio::test]
        async fn a_non_assistant_message_end_leaves_the_opener_armed() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            message_end(&api, &ctx, user()).await;
            assert!(log_events(dir.path(), "todo_first_turn_text_only").is_empty());
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            assert_eq!(log_events(dir.path(), "todo_first_turn_text_only").len(), 1);
        }
        #[tokio::test]
        async fn a_tool_call_reply_and_an_unlogged_run_record_nothing() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant(
                    "toolUse",
                    serde_json::json!([{"type":"toolCall","id":"c","name":"todo","arguments":{}}]),
                ),
            )
            .await;
            assert!(log_events(dir.path(), "todo_first_turn_text_only").is_empty());
            // A run that ends before any provider request records no offered count either.
            arm(&api, &ctx).await;
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            assert!(log_events(dir.path(), "todo_first_turn_text_only").is_empty());
        }
        #[tokio::test]
        async fn a_retried_request_updates_the_offered_count_without_a_second_mode_line() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"model":"m","toolConfig":{"tools":[{"toolSpec":{"name":"todo"}},{"toolSpec":{"name":"read"}},{"toolSpec":{"name":"bash"}}]}}),
                model("bedrock-converse-stream"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            let mode_lines = log_events(dir.path(), "todo_first_turn");
            assert_eq!(mode_lines.len(), 1);
            assert_eq!(mode_lines[0]["mode"], Value::from("forced"));
            let text_only = log_events(dir.path(), "todo_first_turn_text_only");
            assert_eq!(text_only.len(), 1);
            assert_eq!(text_only[0]["count"], Value::from(3));
        }
        #[tokio::test]
        async fn a_later_turn_after_the_run_ends_logs_nothing_again() {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
            let (api, ctx) = (api(), context(dir.path()));
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"}]}),
                model("anthropic-messages"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Done"}])),
            )
            .await;
            assert_eq!(log_events(dir.path(), "todo_first_turn_text_only").len(), 1);
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            message_end(
                &api,
                &ctx,
                assistant(
                    "stop",
                    serde_json::json!([{"type":"text","text":"Done again"}]),
                ),
            )
            .await;
            assert_eq!(log_events(dir.path(), "todo_first_turn_text_only").len(), 1);
            // A second armed opener cleared by AgentEnd before its reply must not log.
            arm(&api, &ctx).await;
            provider_request(
                &api,
                &ctx,
                serde_json::json!({"tools":[{"name":"todo"},{"name":"read"}]}),
                model("anthropic-messages"),
            )
            .await;
            let mut end = maho_ext_api::ExtensionEvent::AgentEnd {
                messages: Vec::new(),
                aborted: None,
                will_retry: None,
                abort_source: None,
            };
            (api.registered.handlers[&maho_ext_api::EventKind::AgentEnd][0])(&mut end, &ctx)
                .await
                .unwrap_or_else(|error| panic!("agent end: {error}"));
            message_end(
                &api,
                &ctx,
                assistant("stop", serde_json::json!([{"type":"text","text":"Late"}])),
            )
            .await;
            assert_eq!(log_events(dir.path(), "todo_first_turn_text_only").len(), 1);
        }
    }
}
