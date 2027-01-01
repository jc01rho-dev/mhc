pub mod always_scope;
pub mod arity;
pub mod auto_credentials;
pub mod auto_paths;
pub mod auto_policy;
pub mod auto_program_rules;
pub mod auto_shell_grammar;
pub mod auto_shell_segments;
pub mod bash_command_segments;
pub mod cli;
pub mod config;
pub mod dispatch;
pub mod dispatch_metadata;
pub mod dispatch_policy;
pub mod evaluate;
pub mod events;
pub mod external_dir;
pub mod external_pattern;
pub mod external_spellings;
pub mod internal_tools;
pub mod non_interactive;
pub mod parsers;
pub mod path_facts;
pub mod path_identity;
pub mod preset_registry;
pub mod prompt;
pub mod read_permission;
pub mod service;
pub mod settings;
pub mod storage;
pub mod types;
pub mod walk_entry_policy;
pub mod wildcard;

use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, FlagType, FlagValue, ToolCallEvent, ToolCallEventResult,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
struct SessionPolicy {
    service: service::PermissionService,
    registry: parsers::ParserRegistry,
    preset_bound: bool,
    /// The session's working directory: walked entries are also judged relative to it (senpi#7687).
    cwd: std::path::PathBuf,
    /// The session this policy belongs to: a reload of the same session carries its answers, another
    /// session's policy does not (senpi#8870).
    session_id: String,
    /// Why the permission setup failed, if it did (senpi#2617, #2624, #6556): a settings file that does not
    /// load refuses every tool call until it does, deny rules included never silently dropped.
    setup_failure: Option<String>,
}
type PolicyState = Arc<Mutex<Option<SessionPolicy>>>;
type PresetRetirement = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
/// The home that the file tools expand `~` to, so the path that is checked is the one that is opened.
fn home_dir() -> Result<String, ExtensionFailure> {
    maho_core::config::home_dir_in(&maho_core::config::current_env())
        .map(|home| home.to_string_lossy().into_owned())
        .ok_or_else(|| ExtensionFailure::new("cannot find the home directory"))
}
/// The kind of shell the terminal tools start for `shell_path`, by the lookup they use themselves.
fn session_shell_kind(shell_path: Option<&str>) -> parsers::ShellKind {
    maho_tools::shell::get_shell_config(shell_path)
        .map_or_else(
            // The configured shell is missing now but may exist when a command runs.
            |_| shell_path.map(maho_tools::shell::resolve_shell_kind),
            |config| config.kind,
        )
        .unwrap_or(parsers::ShellKind::Bash)
}
fn lock_state(state: &PolicyState) -> std::sync::MutexGuard<'_, Option<SessionPolicy>> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// Records a failed permission setup so every later tool call and dispatch refuses (senpi `attach`'s
/// `setupError`, #2617, #2624, #6556): the policy keeps the reason and an empty service, the preset reader
/// reports none, and the dispatch authorizer live from now on refuses too.
fn record_setup_failure(
    state: &PolicyState,
    retirement: &Mutex<Option<dispatch::DispatchRetirement>>,
    preset_retirement: &Mutex<Option<Box<dyn FnOnce() + Send>>>,
    authorizer: Arc<dyn dispatch::DispatchAuthorizer>,
    ctx: &ExtensionContext,
    bus: maho_ext_api::EventBus,
    failure: String,
) -> ExtensionFailure {
    *lock_state(state) = Some(SessionPolicy {
        service: service::PermissionService::with_preset(
            Vec::new(),
            Vec::new(),
            events::PermissionEventEmitter { bus },
            None,
        ),
        registry: parsers::create_builtin_parser_registry_in(
            &ctx.agent_dir,
            parsers::ShellKind::Bash,
        ),
        preset_bound: false,
        cwd: ctx.cwd.clone(),
        session_id: ctx.session_manager.session_id().to_owned(),
        setup_failure: Some(failure.clone()),
    });
    // senpi registers the preset reader before loading, so a failed load reports no preset instead of an
    // older load's.
    let previous_preset = preset_retirement
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(previous) = previous_preset {
        previous();
    }
    // senpi retires the previous authorizer only after a successful load, so a reload from a working setup
    // into a broken one must not leave the old authorizer serving dispatches with no rules.
    let previous = retirement
        .lock()
        .expect("dispatch retirement lock")
        .replace(dispatch::register_dispatch_authorizer(
            &ctx.session_manager,
            authorizer,
        ));
    if let Some(previous) = previous {
        previous.retire();
    }
    ExtensionFailure::new(failure)
}
/// Withdraws a request whose prompt was abandoned before it was answered. A stopped call ends only
/// its own request, not the other waiting calls of the session (senpi#9963).
struct PendingRequest<'a> {
    state: &'a PolicyState,
    id: Option<String>,
}
impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        if let Some(policy) = lock_state(self.state).as_mut() {
            policy.service.withdraw(&id);
        }
    }
}
/// The `tool_call` authorization: every parsed request must be allowed, asked and approved, or the call is blocked.
async fn authorize_tool_call(
    state: &PolicyState,
    counter: &AtomicU64,
    prompt_turn: &tokio::sync::Mutex<()>,
    event: &ToolCallEvent,
    ctx: &ExtensionContext,
    opener_refuses_approvals: bool,
) -> Result<Option<ToolCallEventResult>, ExtensionFailure> {
    // Read under the lock and let it go before anything awaits: the guard is not `Send`.
    let (registry, preset_bound, setup_failure) = {
        let policy = lock_state(state);
        let Some(policy) = policy.as_ref() else {
            return Ok(None);
        };
        (
            policy.registry.clone(),
            policy.preset_bound,
            policy.setup_failure.clone(),
        )
    };
    if let Some(failure) = setup_failure {
        return Ok(Some(ToolCallEventResult {
            block: Some(true),
            reason: Some(format!("Permission setup failed: {failure}")),
            terminate: None,
        }));
    }
    // Only a healthy setup reads the home directory (the parsers expand `~`).
    let home = home_dir()?;
    // The parser may call back into the host (definition resolver, custom permission parsers): run it unlocked.
    let requests = registry.parse(
        &event.tool_name,
        &event.input,
        (&ctx.cwd, std::path::Path::new(&home)),
    );
    let executed = path_identity::executed_of(&requests);
    // Read only once a prompt opens: a call that is decided at once waits for no extra path probe.
    let mut opened = None;
    for parsed in requests {
        // The auto allowlist judges the parsed request itself, so it runs before `parsed` moves into the
        // `Request` below (senpi index.ts passes `approveBlanketAsk` into the same ask).
        let approve_blanket_ask = preset_bound
            && crate::auto_policy::decide_auto(&event.tool_name, &event.input, &parsed, &ctx.cwd)
                .await
                .approve_blanket_ask;
        let mut metadata = event.input.as_object().cloned().unwrap_or_default();
        metadata.insert("toolName".into(), event.tool_name.clone().into());
        let path = metadata
            .get("path")
            .or_else(|| metadata.get("file_path"))
            .cloned()
            .or_else(|| {
                let patch = metadata
                    .get("input")
                    .or_else(|| metadata.get("patchText"))?
                    .as_str()?;
                maho_ext_gpt_apply_patch::text::extract_patched_paths(patch)
                    .into_iter()
                    .next()
                    .map(serde_json::Value::String)
            });
        if let Some(path) = path {
            if config::EDIT_TOOLS.contains(&event.tool_name.as_str()) {
                metadata.insert("filepath".into(), path.clone());
            }
            if event.tool_name == "read" {
                metadata.insert("filePath".into(), path);
            }
        }
        let mut request = types::Request::new(
            format!("permission-{}", counter.fetch_add(1, Ordering::Relaxed) + 1),
            ctx.session_manager.session_id().into(),
            parsed.permission.clone(),
            parsed.patterns.clone(),
            parsed.always.clone(),
            metadata,
        );
        request.original_paths = parsed.original_paths.clone();
        request.wider_always = parsed.wider_always.map(|scope| types::WiderAlways {
            label: scope.label,
            patterns: scope.patterns,
        });
        // senpi pins the requesting call on the request, so a client binds the dialog to the call it
        // approves: with several calls of one tool in flight nothing else names which.
        request.tool = Some(types::RequestTool {
            message_id: None,
            call_id: event.tool_call_id.clone(),
            parent_call_id: event.parent_tool_call_id.clone(),
        });
        let (future, pending, preset_bound) = {
            let mut guard = lock_state(state);
            let Some(policy) = guard.as_mut() else {
                return Ok(None);
            };
            let ask = service::AskOptions {
                auto_approve_ask: parsed.auto_approve_ask,
                rule_aliases: parsed.rule_aliases.clone(),
                executed: parsed.executed.clone(),
                preset_bound: policy.preset_bound,
                approve_blanket_ask,
            };
            let future = policy.service.ask_with(request.clone(), ask);
            let pending = policy
                .service
                .list()
                .iter()
                .any(|entry| entry.id == request.id);
            (future, pending, policy.preset_bound)
        };
        if pending {
            opened.get_or_insert_with(|| path_identity::opened_files(&executed));
            // senpi passes the dispatch abort signal into the prompt; here dropping this future (a
            // dispatch abort or retirement) withdraws its own pending request instead of leaving it open
            // or refusing the session's other requests.
            let mut unanswered = PendingRequest {
                state,
                id: Some(request.id.clone()),
            };
            // senpi#7572: a run whose designated answerer is not connected has nobody to ask, now or when a raised
            // prompt is settled because that answerer left.
            let no_answerer = ctx.ui.answerer() == Some("absent");
            // senpi#9963: a UI that shows one dialog asks for several calls one after another. A second
            // prompt would dismiss the first, which then reads as a "Deny" for both. The turn is held
            // until this prompt's reply is applied.
            let serialized =
                ctx.has_ui && !no_answerer && !opener_refuses_approvals && ctx.ui.single_dialog();
            let _turn = if serialized {
                Some(prompt_turn.lock().await)
            } else {
                None
            };
            // Row 267 / senpi `opener-approvals.ts`: `open_session.context.approvals="refuse"` declares that
            // nobody answers this session's prompts, so an Ask is refused (never prompted) even when a UI is bound.
            let reply = if ctx.has_ui && !no_answerer && !opener_refuses_approvals {
                // Another call's "Deny" or "Allow always" answered this one while it waited for its turn.
                // A state that is gone (retired or never attached) is not a settled request: prompt
                // as before; the pending request's own outcome still decides the call.
                let still_pending = lock_state(state).as_ref().is_none_or(|policy| {
                    policy
                        .service
                        .list()
                        .iter()
                        .any(|pending| pending.id == request.id)
                });
                if !still_pending {
                    // The request was settled while it waited: its recorded outcome (a Deny, or an
                    // "Allow always" that covers it) arrives through `future` below, never as an
                    // allow because no reply of this call's own is applied here.
                    None
                } else {
                    // A "Deny" refuses every other pending request of the session too (`PermissionService::reply`).
                    let other_pending = lock_state(state).as_ref().map_or(0, |policy| {
                        policy
                            .service
                            .list()
                            .iter()
                            .filter(|pending| {
                                pending.session_id == request.session_id && pending.id != request.id
                            })
                            .count()
                    });
                    let shown =
                        prompt::show_permission_prompt_with_pending(ctx, &request, other_pending)
                            .await;
                    Some(
                        if shown.reply == crate::types::Reply::Reject
                            && shown.message.is_none()
                            && ctx.ui.answerer() == Some("absent")
                        {
                            non_interactive::handle_no_ui_with(
                                &request,
                                preset_bound,
                                &events::PermissionEventEmitter::default(),
                                true,
                            )
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?
                        } else {
                            shown
                        },
                    )
                }
            } else {
                // The service already emitted asked; a private bus keeps it from being emitted twice.
                Some(
                    non_interactive::handle_no_ui_with(
                        &request,
                        preset_bound,
                        &events::PermissionEventEmitter::default(),
                        no_answerer,
                    )
                    .map_err(|error| ExtensionFailure::new(error.to_string()))?,
                )
            };
            unanswered.id = None;
            if let Some(reply) = reply
                && let Some(policy) = lock_state(state).as_mut()
            {
                // An "Always" answer takes effect for other open sessions at once: it is appended to the
                // approved store now, not at session shutdown (senpi#2465). The service then drops its own
                // copies, so the shutdown append finds only answers the store did not take, and a rule a
                // person removes from the store asks again here too (senpi#8870).
                let always = (reply.reply == crate::types::Reply::Always).then(|| {
                    reply
                        .always
                        .clone()
                        .unwrap_or_else(|| request.always.clone())
                });
                policy.service.reply(reply);
                if let Some(patterns) = always {
                    let rules: maho_core::permission_rules::Ruleset = patterns
                        .iter()
                        .map(|pattern| maho_core::permission_rules::Rule {
                            preset: false,
                            narrow_only: false,
                            permission: request.permission.clone(),
                            pattern: pattern.clone(),
                            action: maho_core::permission_rules::Action::Allow,
                        })
                        .collect();
                    if !rules.is_empty() {
                        match storage::append_approved(&ctx.agent_dir, &ctx.cwd, &rules) {
                            Ok(stored) => policy.service.answers_stored(&stored),
                            // A failed write (EACCES, ENOSPC, or another process is changing the store)
                            // must not abort the tool call after the ask resolved; the service keeps the
                            // rule, so the shutdown append retries it.
                            Err(error) => maho_ext_api::diagnostic(&format!(
                                "permission: failed to persist an Always answer; it will be retried at shutdown ({error})"
                            )),
                        }
                    }
                }
            }
        }
        // The request's recorded decision, including one another call settled while this call waited
        // for its turn: an allowed request resolves `Ok`, a denied one errors and blocks the call.
        if let Err(error) = future.await {
            return Ok(Some(ToolCallEventResult {
                block: Some(true),
                reason: Some(error.to_string()),
                terminate: None,
            }));
        }
    }
    // SAFETY-DIVERGENCE(permission-system/index.ts): a prompt can stay open for minutes. A link or folder replaced
    // meanwhile would send the call to a file nobody judged, so the whole call is read again and must open the same.
    if let Some(opened) = opened {
        let requests = registry.parse(
            &event.tool_name,
            &event.input,
            (&ctx.cwd, std::path::Path::new(&home)),
        );
        if path_identity::opened_files(&path_identity::executed_of(&requests)) != opened {
            return Ok(Some(ToolCallEventResult {
                block: Some(true),
                reason: Some(TARGET_REPLACED.into()),
                terminate: None,
            }));
        }
    }
    Ok(None)
}
/// The refusal of a call whose target was replaced while its prompt was open.
const TARGET_REPLACED: &str = "A path this call opens changed while permission was being asked: a link or folder on it was replaced, so the approval does not cover the file it leads to now. The call was not run.";
const REFUSE_APPROVALS_CONTEXT_KEY: &str = "approvals";
const REFUSE_APPROVALS_CONTEXT_VALUE: &str = "refuse";

fn context_refuses_approvals(profile: &maho_ext_api::ExtensionSessionProfile) -> bool {
    profile
        .session_context
        .get(REFUSE_APPROVALS_CONTEXT_KEY)
        .is_some_and(|value| value == REFUSE_APPROVALS_CONTEXT_VALUE)
}

pub struct PermissionSystem;
impl Extension for PermissionSystem {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            "permission",
            FlagType::String { default: None },
            Some("Set permission rules (format: tool=action or tool:pattern=action; can be used multiple times)".into()),
        );
        api.register_flag("permission-preset",FlagType::String{default:None},Some("Set permission preset (guarded, full-access, workspace, accept-edits, auto, read-only, or ask)".into()));
        // senpi `opener-approvals.ts` / row 267: `open_session.context.approvals="refuse"` declares
        // that nobody answers this session's prompts, so an Ask is refused (never prompted) even when
        // the session has a UI. The label is frozen in the open-time session profile.
        let opener_refuses_approvals = context_refuses_approvals(&api.profile);
        let state: PolicyState = Arc::new(Mutex::new(None));
        let counter = Arc::new(AtomicU64::new(0));
        // senpi#9963: serializes the prompts of a UI that shows one dialog at a time.
        let prompt_turn: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));
        // senpi#7687: deny rules reach every entry grep, find, glob and ls walk; before session_start
        // attaches the service, every walked entry is left out.
        let walk_state = Arc::clone(&state);
        api.register_filesystem_policy(walk_entry_policy::create_walk_entry_policy(Arc::new(
            move |judge: &mut dyn FnMut(
                &service::PermissionService,
                Option<&std::path::Path>,
            ) -> bool| {
                lock_state(&walk_state)
                    .as_ref()
                    // A failed setup has no rules to judge with: leaving entries out keeps the walk closed.
                    .filter(|policy| policy.setup_failure.is_none())
                    .map(|policy| judge(&policy.service, Some(policy.cwd.as_path())))
            },
        )));
        // senpi createDispatchAuthorizer: tools that dispatch a prepared operation re-check live permission at dispatch.
        let policy_state = Arc::clone(&state);
        let ask_state = Arc::clone(&state);
        let ask_counter = Arc::clone(&counter);
        let ask_prompt_turn = Arc::clone(&prompt_turn);
        let dispatch_authorizer = dispatch_policy::create_dispatch_authorizer(
            Arc::new(move |request, ctx| {
                // Read under the lock and let it go before parsing: the parser may re-enter this policy.
                let (registry, setup_failure) = {
                    let guard = lock_state(&policy_state);
                    let policy = guard
                        .as_ref()
                        .ok_or_else(|| "Permission authorizer is not initialized".to_owned())?;
                    (policy.registry.clone(), policy.setup_failure.clone())
                };
                // senpi `decide` throws on `setupError` before it parses: a stale authorizer must refuse,
                // since an empty ruleset would otherwise only ask.
                if let Some(failure) = setup_failure {
                    return Err(format!("Permission setup failed: {failure}"));
                }
                let home = home_dir().map_err(|error| error.message)?;
                // Parse unlocked: the parser calls the definition resolver and custom permission parsers.
                let requests = registry.parse(
                    &request.tool_name,
                    &request.input,
                    (&ctx.cwd, std::path::Path::new(&home)),
                );
                let guard = lock_state(&policy_state);
                let policy = guard
                    .as_ref()
                    .ok_or_else(|| "Permission authorizer is not initialized".to_owned())?;
                // A reload may have failed while the parse ran: the decision is refused rather than made
                // with the ruleset that just stopped applying.
                if let Some(failure) = &policy.setup_failure {
                    return Err(format!("Permission setup failed: {failure}"));
                }
                Ok(dispatch_policy::decide_dispatch_policy(
                    &policy.service,
                    policy.preset_bound,
                    &requests,
                    ctx,
                ))
            }),
            Arc::new(move |event, ctx| {
                let (state, counter, prompt_turn) = (
                    Arc::clone(&ask_state),
                    Arc::clone(&ask_counter),
                    Arc::clone(&ask_prompt_turn),
                );
                Box::pin(async move {
                    authorize_tool_call(
                        &state,
                        &counter,
                        &prompt_turn,
                        &event,
                        ctx,
                        opener_refuses_approvals,
                    )
                    .await
                })
            }),
        );
        let retirement: Arc<Mutex<Option<dispatch::DispatchRetirement>>> =
            Arc::new(Mutex::new(None));
        let start_state = Arc::clone(&state);
        let runtime = api.runtime.clone();
        let bus = api.events.clone();
        let start_authorizer = Arc::clone(&dispatch_authorizer);
        let start_retirement = Arc::clone(&retirement);
        // senpi registerPermissionPresetReader: other components read the preset in force for the session.
        let preset_retirement: PresetRetirement = Arc::new(Mutex::new(None));
        let start_preset_retirement = Arc::clone(&preset_retirement);
        api.on(EventKind::SessionStart,Arc::new(move|_,ctx|{
            let state=Arc::clone(&start_state);let runtime=runtime.clone();let bus=bus.clone();
            let authorizer=Arc::clone(&start_authorizer);let retirement=Arc::clone(&start_retirement);
            let preset_retirement=Arc::clone(&start_preset_retirement);
            Box::pin(async move{
                // Every failure below is a setup failure (senpi `attach` records `setupError`): the reason is kept,
                // the preset reader is retired and the dispatch authorizer is replaced, then the handler error
                // reports it. A settings file that does not load drops no rule silently - a deny rule included.
                let fail=|failure:String|record_setup_failure(&state,&retirement,&preset_retirement,Arc::clone(&authorizer),ctx,bus.clone(),failure);
                let home=match home_dir(){Ok(home)=>home,Err(error)=>return Err(fail(error.message))};
                // senpi#8324: the rules' manager reads the project file whatever was decided, so a declined project can
                // still narrow; the attached session's own trust decision alone decides whether its preset and rules may widen.
                let project_trusted=ctx.is_project_trusted();
                let mut manager=maho_core::settings_manager::SettingsManager::create(&ctx.cwd.to_string_lossy(),&ctx.agent_dir.to_string_lossy(),&home,true);
                let flag=match runtime.get_flag("permission"){Some(FlagValue::String(value))=>cli::parse_permission_flag_entries(&value),_=>cli::PermissionFlag::default()};
                // SAFETY-DIVERGENCE(permission-system/index.ts): upstream applies the well-formed `--permission` entries and drops the rest unseen; mhc reports each dropped entry with its reason, as a warning notice or a diagnostic line.
                let dropped:Vec<String>=flag.dropped.iter().map(ToString::to_string).collect();
                cli::report_problems(ctx.has_ui,&|line|ctx.ui.notify(line,maho_ext_api::NotificationType::Warning),&maho_ext_api::diagnostic,&dropped);
                let preset=match runtime.get_flag("permission-preset"){
                    Some(FlagValue::String(value))=>match cli::parse_permission_preset_flag(&value){
                        Some(preset)=>Some(preset),
                        None=>return Err(fail(format!("Invalid --permission-preset \"{value}\". Expected one of: guarded, full-access, workspace, accept-edits, auto, read-only, ask."))),
                    },_=>None,
                };
                // senpi settings-load-guard.ts: a settings file that does not load is a setup failure, so no rule
                // (a deny rule included) is silently dropped; the session refuses every tool call until it loads.
                let load_failures=settings::permission_settings_load_failures(&manager);
                if !load_failures.is_empty(){
                    return Err(fail(load_failures.join("\n")));
                }
                let resolved=match settings::resolve_permission_config_for(&manager,&flag.rules,&home,preset,project_trusted){
                    Ok(resolved)=>resolved,
                    Err(error)=>return Err(fail(error.to_string())),
                };
                let preset_bound=resolved.preset==types::PermissionPresetName::Auto;let rules=resolved.rules;
                let preset_in_force=resolved.preset;
                let retire_preset=preset_registry::register_permission_preset_reader(ctx.session_manager.session_id(),Arc::new(move||Some(preset_in_force)));
                let previous_preset=preset_retirement.lock().unwrap_or_else(std::sync::PoisonError::into_inner).replace(Box::new(retire_preset));
                if let Some(previous)=previous_preset{previous();}
                // The store's version from before `approved` is read, so a rule removed while the session
                // starts is seen on the first decision (senpi#8870).
                let (loaded_at,approved)=storage::load_approved_at(&ctx.agent_dir,&ctx.cwd);
                let actions=runtime.session_actions()?;let active=actions.get_active_tools()?;
                let disabled=config::disabled(&active,&rules);actions.set_active_tools(active.into_iter().filter(|name|!disabled.contains(name)).collect())?;
                // The terminal tools take `shellPath` from a project only when it is trusted.
                manager.set_project_trusted(project_trusted);
                let shell = session_shell_kind(manager.get_shell_path().as_deref());
                let mut registry = parsers::create_builtin_parser_registry_in(&ctx.agent_dir, shell);
                let rt = runtime.clone();
                registry.set_definition_resolver(Arc::new(move |name: &str| rt.live_tool_definition(name)));
                let active_preset=types::ActivePermissionPreset{name:preset_in_force,layer:resolved.preset_layer};
    let mut service = service::PermissionService::with_preset(
                    rules.clone(),
                    approved,
                    events::PermissionEventEmitter { bus },
                    Some(active_preset),
                )
                .with_store_paths_loaded_at(&ctx.agent_dir, &ctx.cwd, loaded_at);
                service.set_refuse_approvals(opener_refuses_approvals);
                // The answers the service before this one still holds, those the store does not, carry
                // over a reload of the same session; the read and the replacement share one critical
                // section so no answer answered in between is lost (senpi#8870).
                {
                    let mut guard = lock_state(&state);
                    if let Some(previous) = guard.as_ref()
                        && previous.session_id.as_str() == ctx.session_manager.session_id()
                    {
                        service.carry_answers(&previous.service);
                    }
                    *guard = Some(SessionPolicy {
                        service,
                        registry,
                        preset_bound,
                        cwd: ctx.cwd.clone(),
                        session_id: ctx.session_manager.session_id().to_owned(),
                        setup_failure: None,
                    });
                }
                let previous=retirement.lock().expect("dispatch retirement lock").replace(dispatch::register_dispatch_authorizer(&ctx.session_manager,authorizer));
                if let Some(previous)=previous{previous.retire();}
                if let Some(notice)=&resolved.notice{ctx.ui.notify(notice,maho_ext_api::NotificationType::Warning);}
                Ok(EventResult::None)
            })
        }));
        let call_state = Arc::clone(&state);
        let call_counter = Arc::clone(&counter);
        let call_prompt_turn = Arc::clone(&prompt_turn);
        let call_runtime = api.runtime.clone();
        api.on(
            EventKind::ToolCall,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&call_state);
                let counter = Arc::clone(&call_counter);
                let prompt_turn = Arc::clone(&call_prompt_turn);
                let runtime = call_runtime.clone();
                let authorizer = Arc::clone(&dispatch_authorizer);
                Box::pin(async move {
                    let ExtensionEvent::ToolCall(event) = event else {
                        return Ok(EventResult::None);
                    };
                    // A failed setup refuses the call before anything is prepared: the dispatch policy would
                    // report the same failure as an extension error instead of a blocked call.
                    let setup_failure = lock_state(&state)
                        .as_ref()
                        .and_then(|policy| policy.setup_failure.clone());
                    if let Some(failure) = setup_failure {
                        return Ok(EventResult::ToolCall(ToolCallEventResult {
                            block: Some(true),
                            reason: Some(format!("Permission setup failed: {failure}")),
                            terminate: None,
                        }));
                    }
                    // senpi prepareMcpDispatchApproval: the policy and operation presented now are what an approval covers.
                    let approve = dispatch_metadata::prepare_mcp_dispatch_approval(
                        |name| runtime.live_tool_definition(name),
                        event,
                        ctx,
                        authorizer.as_ref(),
                    )
                    .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                    if let Some(blocked) = authorize_tool_call(
                        &state,
                        &counter,
                        &prompt_turn,
                        event,
                        ctx,
                        opener_refuses_approvals,
                    )
                    .await?
                    {
                        return Ok(EventResult::ToolCall(blocked));
                    }
                    if let Some(approve) = approve {
                        approve
                            .approve()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                    }
                    Ok(EventResult::None)
                })
            }),
        );
        // senpi forgetDispatchApproval: a finished call's approval must not outlive it.
        api.on(
            EventKind::ToolResult,
            Arc::new(|_, _| {
                Box::pin(async {
                    if let Some(input) = maho_ext_api::invocation_input::current_invocation_input()
                    {
                        dispatch::forget_dispatch_approval(&input);
                    }
                    Ok(EventResult::None)
                })
            }),
        );
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_, ctx| {
                let state = Arc::clone(&state);
                let retirement = Arc::clone(&retirement);
                Box::pin(async move {
                    if let Some(retirement) =
                        retirement.lock().expect("dispatch retirement lock").take()
                    {
                        retirement.retire();
                    }
                    let mut guard = lock_state(&state);
                    if let Some(policy) = guard.as_mut() {
                        let approved = policy.service.session_approved();
                        storage::append_approved(&ctx.agent_dir, &ctx.cwd, &approved)
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        for request in policy.service.list() {
                            policy.service.reply(types::ReplyInput {
                                refusal: None,
                                request_id: request.id,
                                reply: types::Reply::Reject,
                                message: None,
                                always: None,
                            });
                        }
                    }
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::types::*;
    use maho_ext_api::{
        ExtensionSessionProfile, ExtensionUi, ExtensionUiDialogOptions, ModelRegistry,
        SessionManager, ToolCallEvent, ToolSessionManager, UiFuture,
    };
    use std::sync::Arc;

    struct NoopSession;
    impl ToolSessionManager for NoopSession {
        fn session_id(&self) -> &str {
            "sess-267"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl SessionManager for NoopSession {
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
    struct NoopUi;
    /// Review spy: counts how often the permission prompt actually reaches the UI (`select` is the
    /// method authorize_tool_call uses) and answers "Allow once". With the refuse flag on, no prompt may occur.
    struct SpyUi {
        prompts: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ExtensionUi for NoopUi {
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
        fn notify(&self, _: &str, _: NotificationType) {}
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no ui")) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }
    impl ExtensionUi for SpyUi {
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            self.prompts.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Some("Allow once".to_owned()) })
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
        fn notify(&self, _: &str, _: NotificationType) {}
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no ui")) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }
    /// Holds every prompt open until the test answers it, so a call can be stopped while its prompt
    /// waits and the test can see which calls asked.
    type HeldPrompt = (String, tokio::sync::oneshot::Sender<Option<String>>);
    struct HoldUi {
        prompts: tokio::sync::mpsc::UnboundedSender<HeldPrompt>,
    }
    impl ExtensionUi for HoldUi {
        fn select<'a>(
            &'a self,
            title: &'a str,
            _: &'a [String],
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            let title = title.to_owned();
            let prompts = self.prompts.clone();
            Box::pin(async move {
                let (answer, wait) = tokio::sync::oneshot::channel();
                if prompts.send((title, answer)).is_err() {
                    return None;
                }
                wait.await.unwrap_or(None)
            })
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
        fn notify(&self, _: &str, _: NotificationType) {}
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no ui")) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }
    /// A terminal-like UI that shows one dialog (senpi#9963): the first prompt stays open until the
    /// test releases it, and every later prompt answers at once. A second prompt opened while the
    /// first is shown would replace it in the real terminal.
    struct SingleDialogUi {
        prompts: Arc<std::sync::atomic::AtomicUsize>,
        hold: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        first_answer: &'static str,
    }
    impl ExtensionUi for SingleDialogUi {
        fn single_dialog(&self) -> bool {
            true
        }
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            let prompt = self.prompts.fetch_add(1, Ordering::Relaxed) + 1;
            if prompt == 1 {
                let hold = self
                    .hold
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let answer = self.first_answer;
                Box::pin(async move {
                    if let Some(hold) = hold {
                        let _ = hold.await;
                    }
                    Some(answer.to_owned())
                })
            } else {
                Box::pin(async { Some("Allow once".to_owned()) })
            }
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
        fn notify(&self, _: &str, _: NotificationType) {}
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
            Box::pin(async { Err(maho_ext_api::ExtensionFailure::new("no ui")) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }
    struct NoModels;
    impl ModelRegistry for NoModels {
        fn get_all(&self) -> Vec<maho_ext_api::Model> {
            vec![]
        }
        fn get_available(&self) -> Vec<maho_ext_api::Model> {
            vec![]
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

    fn base_context() -> maho_ext_api::ExtensionContext {
        base_context_with_ui(Arc::new(NoopUi))
    }

    fn base_context_with_ui(ui: Arc<dyn ExtensionUi>) -> maho_ext_api::ExtensionContext {
        maho_ext_api::ExtensionContext {
            ui,
            mode: maho_ext_api::ExtensionMode::Print,
            has_ui: true,
            cwd: std::path::PathBuf::from("/tmp/project"),
            agent_dir: std::path::PathBuf::from("/tmp/agent"),
            session_manager: Arc::new(NoopSession),
            model_registry: Arc::new(NoModels),
            model: None,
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
            is_project_trusted_fn: Arc::new(|| false),
            is_compacting_fn: Arc::new(|| false),
            get_system_prompt_fn: Arc::new(String::new),
            get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
            registered_mcp_servers: Vec::new(),
            update_tool_hook_status: None,
            idle_coordinator: None,
            logger: None,
            defer_macrotask: None,
            compaction_signal: Arc::new(Mutex::new(None)),
        }
    }

    fn setup_policy_with_rule(
        action: types::Action,
        agent_dir: &std::path::Path,
        project_dir: &std::path::Path,
    ) -> PolicyState {
        // A rule that drives bash to the given decision so the approval path is exercised.
        let rules = vec![types::Rule {
            preset: false,
            narrow_only: false,
            permission: "bash".into(),
            pattern: "*".into(),
            action,
        }];
        let registry =
            parsers::create_builtin_parser_registry_in(agent_dir, parsers::ShellKind::Bash);
        let policy = SessionPolicy {
            service: service::PermissionService::with_preset(
                rules,
                Vec::new(),
                events::PermissionEventEmitter::default(),
                None,
            )
            .with_store_paths(agent_dir, project_dir),
            registry,
            preset_bound: false,
            cwd: project_dir.to_path_buf(),
            session_id: "sess-267".into(),
            setup_failure: None,
        };
        Arc::new(Mutex::new(Some(policy)))
    }

    fn setup_policy_with_ask_rule(
        agent_dir: &std::path::Path,
        project_dir: &std::path::Path,
    ) -> PolicyState {
        setup_policy_with_rule(types::Action::Ask, agent_dir, project_dir)
    }

    fn bash_event() -> ToolCallEvent {
        ToolCallEvent {
            tool_name: "bash".into(),
            tool_call_id: "call-1".into(),
            parent_tool_call_id: None,
            input: serde_json::json!({"command": "echo hi"}),
        }
    }

    /// senpi#9963: a UI that shows one dialog asks for two calls one after another. The second call
    /// waits for its turn instead of opening a prompt that would dismiss the first.
    #[tokio::test]
    async fn a_single_dialog_ui_asks_for_two_calls_one_after_another() {
        use std::future::Future;
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompt_turn = tokio::sync::Mutex::new(());
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release_first, hold_first) = tokio::sync::oneshot::channel::<()>();
        let ctx = base_context_with_ui(Arc::new(SingleDialogUi {
            prompts: Arc::clone(&prompts),
            hold: Mutex::new(Some(hold_first)),
            first_answer: "Allow once",
        }));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let first_event = bash_event();
        let mut first = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &first_event,
            &ctx,
            false,
        ));
        assert!(
            first.as_mut().poll(&mut cx).is_pending(),
            "the first prompt stays open"
        );
        assert_eq!(prompts.load(Ordering::Relaxed), 1);
        let mut second_event = bash_event();
        second_event.tool_call_id = "call-2".into();
        let mut second = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &second_event,
            &ctx,
            false,
        ));
        assert!(
            second.as_mut().poll(&mut cx).is_pending(),
            "the second call waits for its turn while the first prompt is open"
        );
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            1,
            "the second prompt must not open while the first is shown"
        );
        let _ = release_first.send(());
        let first_result = first.await.expect("first call runs");
        let second_result = second.await.expect("second call runs");
        assert!(first_result.is_none_or(|result| result.block != Some(true)));
        assert!(second_result.is_none_or(|result| result.block != Some(true)));
        assert_eq!(prompts.load(Ordering::Relaxed), 2);
    }

    /// senpi#9963: a "Deny" answered for the first call refuses the second call that waited for its
    /// turn. Its recorded reject arrives through the pending request's own channel, never as an
    /// allow because this call has no reply of its own to apply.
    #[tokio::test]
    async fn a_deny_answered_while_a_call_waits_for_its_turn_blocks_it() {
        use std::future::Future;
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompt_turn = tokio::sync::Mutex::new(());
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release_first, hold_first) = tokio::sync::oneshot::channel::<()>();
        let ctx = base_context_with_ui(Arc::new(SingleDialogUi {
            prompts: Arc::clone(&prompts),
            hold: Mutex::new(Some(hold_first)),
            first_answer: "Deny",
        }));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let first_event = bash_event();
        let mut first = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &first_event,
            &ctx,
            false,
        ));
        assert!(
            first.as_mut().poll(&mut cx).is_pending(),
            "the first prompt stays open"
        );
        let mut second_event = bash_event();
        second_event.tool_call_id = "call-2".into();
        let mut second = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &second_event,
            &ctx,
            false,
        ));
        assert!(
            second.as_mut().poll(&mut cx).is_pending(),
            "the second call waits for its turn while the first prompt is open"
        );
        let _ = release_first.send(());
        let first_result = first
            .await
            .expect("no extension failure")
            .expect("the denied call is blocked");
        assert_eq!(first_result.block, Some(true));
        let second_result = second
            .await
            .expect("no extension failure")
            .expect("the deny recorded while it waited blocks the second call too");
        assert_eq!(second_result.block, Some(true));
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            1,
            "the second call is refused by the recorded deny, not by a prompt of its own"
        );
    }

    /// senpi#9963: an "Allow always" answered for the first call settles the second call that waited
    /// for its turn as allowed: it passes without a prompt of its own.
    #[tokio::test]
    async fn an_allow_always_answered_while_a_call_waits_for_its_turn_allows_it() {
        use std::future::Future;
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompt_turn = tokio::sync::Mutex::new(());
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release_first, hold_first) = tokio::sync::oneshot::channel::<()>();
        let ctx = base_context_with_ui(Arc::new(SingleDialogUi {
            prompts: Arc::clone(&prompts),
            hold: Mutex::new(Some(hold_first)),
            first_answer: "Allow always",
        }));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let first_event = bash_event();
        let mut first = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &first_event,
            &ctx,
            false,
        ));
        assert!(
            first.as_mut().poll(&mut cx).is_pending(),
            "the first prompt stays open"
        );
        let mut second_event = bash_event();
        second_event.tool_call_id = "call-2".into();
        let mut second = Box::pin(authorize_tool_call(
            &state,
            &counter,
            &prompt_turn,
            &second_event,
            &ctx,
            false,
        ));
        assert!(
            second.as_mut().poll(&mut cx).is_pending(),
            "the second call waits for its turn while the first prompt is open"
        );
        let _ = release_first.send(());
        let first_result = first.await.expect("no extension failure");
        assert!(
            first_result.is_none_or(|result| result.block != Some(true)),
            "an always-allow runs the first call"
        );
        let second_result = second.await.expect("no extension failure");
        assert!(
            second_result.is_none_or(|result| result.block != Some(true)),
            "the always-allow covers the waiting call"
        );
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            1,
            "the waiting call is allowed by the recorded always-allow, not a second prompt"
        );
    }

    /// Row 267 / senpi `opener-approvals.ts`: `open_session.context.approvals="refuse"` declares that
    /// nobody answers this session's prompts, so an Ask is refused (never prompted) even with a UI.
    /// The spy UI counts `select` calls: 0 prompts proves the refuse branch was taken (removing it
    /// would prompt once and let the call through).
    #[tokio::test]
    async fn approvals_refuse_context_blocks_an_ask_even_with_ui() {
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctx = base_context_with_ui(Arc::new(SpyUi {
            prompts: Arc::clone(&prompts),
        }));
        assert!(ctx.has_ui, "precondition: UI is bound");
        let result = authorize_tool_call(
            &state,
            &counter,
            &tokio::sync::Mutex::new(()),
            &bash_event(),
            &ctx,
            true,
        )
        .await
        .expect("no extension failure")
        .expect("ask must be blocked");
        assert_eq!(result.block, Some(true));
        let reason = result.reason.unwrap_or_default();
        let lower = reason.to_lowercase();
        assert!(
            lower.contains("permission required")
                || lower.contains("denied")
                || lower.contains("reject"),
            "refusal reason must explain the denied permission, got: {reason}"
        );
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            0,
            "refuse context must never prompt"
        );
    }

    /// Contrast for the test above: without the refuse flag the same Ask DOES prompt (the spy
    /// answers "Allow once", so the call passes). Proves the spy can observe a prompt.
    #[tokio::test]
    async fn approvals_allowed_context_prompts_for_an_ask() {
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctx = base_context_with_ui(Arc::new(SpyUi {
            prompts: Arc::clone(&prompts),
        }));
        assert!(ctx.has_ui, "precondition: UI is bound");
        let result = authorize_tool_call(
            &state,
            &counter,
            &tokio::sync::Mutex::new(()),
            &bash_event(),
            &ctx,
            false,
        )
        .await
        .expect("no extension failure");
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            1,
            "without the refuse flag the Ask must prompt exactly once"
        );
        assert!(
            result.is_none_or(|r| r.block != Some(true)),
            "answering Allow once must let the call through"
        );
    }

    /// senpi#9963: stopping one call withdraws only its own request; the other calls of the session
    /// still ask and run.
    #[tokio::test]
    async fn stopping_one_call_leaves_the_other_calls_asking() {
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state = setup_policy_with_ask_rule(agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let ctx = base_context_with_ui(Arc::new(HoldUi { prompts }));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
        let event = |command: &str, call: &str| ToolCallEvent {
            tool_name: "bash".into(),
            tool_call_id: call.into(),
            parent_tool_call_id: None,
            input: serde_json::json!({"command": command}),
        };
        let stopped_event = event("echo stopped", "call-1");
        let kept_event = event("echo kept", "call-2");
        let prompt_turn = tokio::sync::Mutex::new(());
        let stopped = async {
            tokio::select! {
                biased;
                _ = stop_rx => {}
                _ = authorize_tool_call(&state, &counter, &prompt_turn, &stopped_event, &ctx, false) => {}
            }
            let _ = stopped_tx.send(());
        };
        let driver = async {
            // The first call's prompt is open; start the second call only then and poll it once so
            // its request is registered and it waits for the single-dialog turn, deterministically.
            let (first_title, first_answer) = asked.recv().await.expect("first prompt");
            assert!(first_title.contains("echo stopped"), "{first_title}");
            let kept =
                authorize_tool_call(&state, &counter, &prompt_turn, &kept_event, &ctx, false);
            tokio::pin!(kept);
            tokio::select! {
                biased;
                _ = &mut kept => panic!("the second call must wait for its turn"),
                _ = std::future::ready(()) => {}
            }
            let pending = lock_state(&state).as_ref().expect("policy").service.list();
            assert_eq!(pending.len(), 2, "both calls wait for an answer");
            stop_tx.send(()).expect("stop the first call");
            stopped_rx.await.expect("the first call dropped");
            let pending = lock_state(&state).as_ref().expect("policy").service.list();
            assert_eq!(pending.len(), 1, "the other call's request stays");
            // Poll the second call together with the answer: it only asks once it takes the
            // dialog turn, so awaiting the prompt before polling `kept` would deadlock.
            let answer_second = async {
                let (second_title, second_answer) = asked.recv().await.expect("second prompt");
                assert!(second_title.contains("echo kept"), "{second_title}");
                second_answer
                    .send(Some("Allow once".into()))
                    .expect("answer");
            };
            let (kept_result, ()) = tokio::join!(kept, answer_second);
            drop(first_answer);
            kept_result
        };
        let ((), kept_result) = tokio::join!(stopped, driver);
        assert!(
            kept_result.expect("no extension failure").is_none(),
            "stopping one call must not refuse the other calls of the session"
        );
    }

    /// Row 267 (review LOW): a Deny rule still refuses in a refuse-approvals session, without any
    /// prompt (Deny never prompts).
    #[tokio::test]
    async fn approvals_refuse_context_denies_a_deny_rule_without_prompting() {
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state =
            setup_policy_with_rule(types::Action::Deny, agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctx = base_context_with_ui(Arc::new(SpyUi {
            prompts: Arc::clone(&prompts),
        }));
        let result = authorize_tool_call(
            &state,
            &counter,
            &tokio::sync::Mutex::new(()),
            &bash_event(),
            &ctx,
            true,
        )
        .await
        .expect("no extension failure")
        .expect("deny rule must block");
        assert_eq!(result.block, Some(true));
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            0,
            "a Deny rule never prompts"
        );
    }

    /// Row 267: an allowed action still passes in a refuse-approvals session.
    #[tokio::test]
    async fn approvals_refuse_context_allows_an_allowed_action() {
        let agent_dir = tempfile::tempdir().expect("agent tempdir");
        let project_dir = tempfile::tempdir().expect("project tempdir");
        let state =
            setup_policy_with_rule(types::Action::Allow, agent_dir.path(), project_dir.path());
        let counter = AtomicU64::new(0);
        let ctx = base_context();
        let result = authorize_tool_call(
            &state,
            &counter,
            &tokio::sync::Mutex::new(()),
            &bash_event(),
            &ctx,
            true,
        )
        .await
        .expect("no extension failure");
        assert!(
            result.is_none(),
            "an explicitly allowed action must pass even when approvals are refused"
        );
    }

    #[test]
    fn approvals_context_flag_detected() {
        let mut profile = ExtensionSessionProfile::default();
        assert!(!context_refuses_approvals(&profile));
        profile
            .session_context
            .insert("approvals".into(), "refuse".into());
        assert!(context_refuses_approvals(&profile));
        profile
            .session_context
            .insert("approvals".into(), "allow".into());
        assert!(!context_refuses_approvals(&profile));
    }
}
