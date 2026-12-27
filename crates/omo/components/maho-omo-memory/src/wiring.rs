use crate::{
    journal_wiring::BranchConversation,
    status_live::MemoryFooterUi,
    wiring_reflection_live::MemoryReflectionLiveWiring,
    wiring_runtime::MemoryRuntimeWiring,
    wiring_types::{MemoryAfterBindInput, MemoryWiringOptions},
};
pub struct MemoryWiring {
    pub runtime: MemoryRuntimeWiring,
    pub reflection_live: MemoryReflectionLiveWiring,
    pub skills_usage: crate::skills_usage_wiring::SkillsUsageTrackers,
    pub maintenance: crate::memory_maintenance::MemoryMaintenance,
    evaluators: Vec<Box<dyn crate::shutdown_drain::ShutdownEvaluator>>,
    pub seams: crate::wiring_types::MemoryWiringSeams,
    live_hosts: std::collections::BTreeMap<
        String,
        (
            std::sync::Arc<maho_ext_api::ExtensionApi>,
            std::sync::Arc<dyn maho_ext_api::ExtensionUi>,
        ),
    >,
    footer_ticker: bool,
    pub provenance_by_session: std::collections::HashMap<String, maho_ext_api::ForkProvenance>,
    /// Which sessions this run accepted input from and which finished their initial reconciliation.
    /// Shared via `Arc` so `Input` and `InputDisposition` hooks record activity without waiting on
    /// `MemoryWiring`'s async mutex while shutdown or settle work is running.
    pub user_activity: std::sync::Arc<crate::user_activity::MemoryUserActivity>,
    /// Stuck-holder notices already shown, keyed `<session>:<run>`: a holder that stays held is reported once.
    stale_lock_notices_shown: std::collections::BTreeSet<String>,
    /// Holders this session already asked reconciliation to settle, keyed `<session>:<run>`.
    stale_holder_reconciles: std::collections::BTreeSet<String>,
    /// Each bound session's identity-wide recovery pass, running beside its turns (#12355): never awaited
    /// by a bind or a turn end, retired on rebind and shutdown, and awaited only by the shutdown drain.
    session_reconciles: std::collections::BTreeMap<String, tokio::task::JoinHandle<()>>,
}
/// The bind's identity-wide recovery pass with its failure logged (pin `logBindReconcileFailure`): the
/// pass runs beside the turn, so a failure is reported here and never fails the bind or a turn end.
pub async fn run_session_reconcile(
    work: impl std::future::Future<Output = Result<(), String>>,
    warn: &(dyn Fn(&str) + Send + Sync),
) {
    if let Err(error) = work.await {
        warn(&format!("memory bind-time reconcile failed: {error}"));
    }
}
pub fn create_memory_wiring(options: MemoryWiringOptions) -> MemoryWiring {
    MemoryWiring {
        runtime: options.runtime,
        reflection_live: Default::default(),
        skills_usage: options.skills_usage,
        maintenance: crate::memory_maintenance::MemoryMaintenance::new(Default::default()),
        evaluators: vec![],
        seams: Default::default(),
        live_hosts: Default::default(),
        footer_ticker: false,
        provenance_by_session: Default::default(),
        user_activity: Default::default(),
        stale_lock_notices_shown: Default::default(),
        stale_holder_reconciles: Default::default(),
        session_reconciles: Default::default(),
    }
}
/// The host UI the sync notices are written to (`SyncNoticeUi`).
struct NativeSyncNotice(std::sync::Arc<dyn maho_ext_api::ExtensionUi>);
impl crate::sync_status_cached::SyncNoticeUi for NativeSyncNotice {
    fn notify(&self, message: &str, level: &str) {
        let kind = match level {
            "error" => maho_ext_api::NotificationType::Error,
            "warning" => maho_ext_api::NotificationType::Warning,
            _ => maho_ext_api::NotificationType::Info,
        };
        self.0.notify(message, kind);
    }
}
struct NativeFooter(crate::wiring_context::StatusHandle);
impl NativeFooter {
    fn new(ui: std::sync::Arc<dyn maho_ext_api::ExtensionUi>) -> Self {
        Self(crate::wiring_context::StatusHandle::from_extension_ui(ui))
    }
}
impl MemoryFooterUi for NativeFooter {
    fn set_status(&mut self, key: &str, text: &str) {
        self.0.set_status(key, Some(text));
    }
    fn begin_refresh(&mut self) -> Option<crate::wiring_context::StatusHandle> {
        Some(crate::wiring_context::sequenced_status(&self.0))
    }
}
/// Bound-session live surface for the bind-time completion drain (pin `wiring-reflection-live.ts`
/// bind: liveSession built from createReflectionCompletionApi(pi) and readUi(eventCtx)).
struct NativeBindLive<'a> {
    api: maho_ext_api::ExtensionApi,
    context: &'a maho_ext_api::ExtensionContext,
    initial: crate::wiring_types::NativeInitialStatus,
    warn: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
}
impl crate::worker::completion_delivery::ReflectionLiveSession for NativeBindLive<'_> {
    fn session_id(&self) -> &str {
        self.context.session_manager.session_id()
    }
    fn append_entry(&mut self, kind: &str, data: serde_json::Value) {
        if let Err(error) = self.api.append_entry(kind, Some(data)) {
            // A retired ctx means the session this entry would journal into is gone (#7946, #10339): best-effort, not a failure.
            if !crate::stale_extension_context::is_stale_extension_context_error(&error.to_string())
            {
                (self.warn)(&format!("memory reflection entry failed: {error}"));
            }
        }
    }
    fn notify(&mut self, message: &str, warning: bool) -> Result<(), String> {
        self.context.ui.notify(
            message,
            if warning {
                maho_ext_api::NotificationType::Warning
            } else {
                maho_ext_api::NotificationType::Info
            },
        );
        Ok(())
    }
    fn warn(&mut self, message: &str, error: &str) {
        (self.warn)(&format!("{message}: {error}"));
    }
    fn on_completion(&mut self, _: &str) {}
}
impl crate::worker::health_alert::ReflectionHealthLiveSession for NativeBindLive<'_> {
    fn session_id(&self) -> &str {
        self.context.session_manager.session_id()
    }
    fn has_ui(&self) -> bool {
        self.context.has_ui
    }
    fn append_entry(
        &mut self,
        name: &str,
        entry: &crate::worker::health_alert::ReflectionHealthEntry,
    ) {
        match serde_json::to_value(entry) {
            Ok(data) => crate::worker::completion_delivery::ReflectionLiveSession::append_entry(
                self, name, data,
            ),
            Err(error) => (self.warn)(&error.to_string()),
        }
    }
    fn notify(&mut self, message: &str, _: &str) {
        self.context
            .ui
            .notify(message, maho_ext_api::NotificationType::Warning);
    }
}
impl crate::wiring_reflection_live::ReflectionBindLive for NativeBindLive<'_> {
    fn refresh_initial_status(&mut self, identity: &crate::context::MemoryIdentityContext) {
        (self.initial)(identity, self.context);
    }
    fn completions(
        &mut self,
    ) -> &mut dyn crate::worker::completion_delivery::ReflectionLiveSession {
        self
    }
    fn health(&mut self) -> &mut dyn crate::worker::health_alert::ReflectionHealthLiveSession {
        self
    }
}
/// Footer animation driver repainting on the shared 90ms boundaries (omo
/// 53bda65e39): each sleep lasts until the next epoch frame boundary and
/// each tick paints the wall-clock phase via `tick_session_at`.
/// Runs on its own thread and exits once the footer stops animating; call outside async context.
fn wall_now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

pub fn spawn_footer_ticker(
    wiring: std::sync::Arc<tokio::sync::Mutex<MemoryWiring>>,
) -> std::io::Result<()> {
    let ticker = wiring.clone();
    let spawned = std::thread::Builder::new()
        .name("memory-footer".into())
        .spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(
                    crate::status_live::next_repaint_delay_ms(wall_now_ms()),
                ));
                let mut guard = ticker.blocking_lock();
                let sessions = guard.reflection_live.footer.animating_sessions();
                if sessions.is_empty() {
                    guard.footer_ticker = false;
                    return;
                }
                for session in sessions {
                    let Some((_, ui)) = guard.live_hosts.get(&session).cloned() else {
                        guard.reflection_live.footer.stop_session(&session);
                        continue;
                    };
                    guard.reflection_live.footer.tick_session_at(
                        &session,
                        &mut NativeFooter::new(ui),
                        wall_now_ms(),
                    );
                }
            }
        });
    if spawned.is_err()
        && let Ok(mut guard) = wiring.try_lock()
    {
        guard.footer_ticker = false;
    }
    spawned.map(|_| ())
}
/// Pin `memory/index.ts:100-111` + `wiring-runtime.ts:51-52`: `session_start` replaces the session
/// state, so a session that does not rebind (disabled, identity conflict) resolves no context.
/// Registered before the component's own `session_start`, which rebinds through `after_bind`.
fn register_session_reset_handler(
    api: &mut maho_ext_api::ExtensionApi,
    wiring: std::sync::Arc<tokio::sync::Mutex<MemoryWiring>>,
) {
    api.on(
        maho_ext_api::EventKind::SessionStart,
        std::sync::Arc::new(move |_, context| {
            let wiring = wiring.clone();
            Box::pin(async move {
                wiring
                    .lock()
                    .await
                    .unbind(context.session_manager.session_id());
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
}
/// Production settled handler (pin `wiring-static.ts:96-111` agent_settled: journal reconcile, facts, footer).
fn register_settled_handler(
    api: &mut maho_ext_api::ExtensionApi,
    wiring: std::sync::Arc<tokio::sync::Mutex<MemoryWiring>>,
    handle: std::sync::Arc<maho_ext_api::ExtensionApi>,
    now: std::sync::Arc<dyn Fn() -> f64 + Send + Sync>,
    warn: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) {
    api.on(
        maho_ext_api::EventKind::AgentSettled,
        std::sync::Arc::new(move |_, context| {
            let wiring = wiring.clone();
            let api = handle.clone();
            let now = now.clone();
            let warn = warn.clone();
            Box::pin(async move {
                let session = context.session_manager.session_id();
                let provenance = context.session_manager.fork_provenance();
                let mut ui = NativeFooter::new(context.ui.clone());
                let observer = maho_ext_api::current_settle_observer();
                let signal = observer
                    .as_ref()
                    .map(maho_ext_api::SettleObserver::tool_signal);
                let journals = wiring.lock().await.journals_session(session);
                // Read outside the wiring lock, and only for a session that journals it.
                let mut conversation = if journals {
                    BranchConversation::read(context.session_manager.as_ref())
                } else {
                    BranchConversation::unread(context.session_manager.as_ref())
                };
                let mut locked = wiring.lock().await;
                if !journals && locked.journals_session(session) {
                    // Bound since the check, by a bind that may have read the branch before this
                    // turn's last message.
                    drop(locked);
                    conversation = BranchConversation::read(context.session_manager.as_ref());
                    locked = wiring.lock().await;
                }
                if let Some(prov) = provenance {
                    locked.record_provenance(session, prov);
                }
                if let Some(observer) = observer.as_ref().filter(|_| !conversation.is_empty()) {
                    observer.phase("onSettled.journal.reconcileSession")?;
                }
                locked
                    .on_settled_observed(
                        session,
                        conversation,
                        &api,
                        now() as i64,
                        Some(&mut ui),
                        signal.as_ref(),
                        |session, error| {
                            warn(&format!("journal reconcile failed: {session}: {error}"))
                        },
                    )
                    .map_err(maho_ext_api::ExtensionFailure::new)?;
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
}
impl MemoryWiring {
    pub fn register_native(
        wiring: std::sync::Arc<tokio::sync::Mutex<Self>>,
        component: &std::sync::Arc<crate::index::MemoryComponent>,
        api: &mut maho_ext_api::ExtensionApi,
        options: crate::wiring_types::NativeMemoryWiringOptions,
        register_static: impl FnOnce(&mut maho_ext_api::ExtensionApi),
    ) -> Result<bool, String> {
        let user_activity = wiring
            .try_lock()
            .map_err(|_| "memory wiring is busy during registration".to_string())?
            .user_activity
            .clone();
        let input_activity = user_activity.clone();
        api.on(
            maho_ext_api::EventKind::Input,
            std::sync::Arc::new(move |event, ctx| {
                let user_activity = input_activity.clone();
                let input = match event {
                    maho_ext_api::ExtensionEvent::Input(input)
                        if input.source != maho_ext_api::InputSource::Extension
                            && !input.text.trim().is_empty() =>
                    {
                        Some(input.input_id.clone())
                    }
                    _ => None,
                };
                let session = ctx.session_manager.session_id().to_string();
                Box::pin(async move {
                    if let Some(input) = input {
                        user_activity.record_input(&input, &session);
                    }
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
        api.on(
            maho_ext_api::EventKind::InputDisposition,
            std::sync::Arc::new(move |event, _| {
                let user_activity = user_activity.clone();
                let input = match event {
                    maho_ext_api::ExtensionEvent::InputDisposition {
                        input_id,
                        disposition,
                    } => Some((
                        input_id.clone(),
                        match disposition {
                            maho_ext_api::InputDisposition::Started => "started",
                            maho_ext_api::InputDisposition::Queued => "queued",
                            _ => "rejected",
                        },
                    )),
                    _ => None,
                };
                Box::pin(async move {
                    if let Some((id, state)) = input {
                        user_activity.disposition(&id, state);
                    }
                    Ok(maho_ext_api::EventResult::None)
                })
            }),
        );
        let handle = std::sync::Arc::new(maho_ext_api::ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let bind_wiring = wiring.clone();
        let bind_handle = handle.clone();
        let initial = options.initial_status;
        let facts = options.facts;
        let reconcile = options.reconcile;
        let recovery = reconcile.clone();
        wiring
            .try_lock()
            .map_err(|_| "memory wiring is busy during registration".to_string())?
            .seams
            .reconcile_runs = Some(std::sync::Arc::new(move |identity| {
            let recovery = recovery.clone();
            let identity = identity.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(recovery(identity))
            })
            .join()
            .map_err(|_| "memory stale-holder reconciliation panicked".to_string())?
        }));
        let now = options.now.clone();
        let journal_warn = options.warn.clone();
        let shutdown_wiring = wiring.clone();
        let shutdown_now = options.now.clone();
        let shutdown_warn = options.warn.clone();
        // Pin `wiring-static.ts:96-111`: the settled journal/facts/footer handler is registered before
        // the reflection trigger (:183) and dream trigger (:184), so a settle journals its final turn first.
        let settled_wiring = wiring.clone();
        let settled_handle = handle.clone();
        let settled_now = options.now.clone();
        let settled_warn = options.warn.clone();
        let unbind_wiring = wiring.clone();
        let register_static = move |api: &mut maho_ext_api::ExtensionApi| {
            register_session_reset_handler(api, unbind_wiring);
            register_settled_handler(
                api,
                settled_wiring,
                settled_handle,
                settled_now,
                settled_warn,
            );
            register_static(api);
        };
        let registered = component.register(
            api,
            crate::index::MemoryComponentHooks {
                after_bind: std::sync::Arc::new(move |session, identity, context| {
                    let wiring = bind_wiring.clone();
                    let api = bind_handle.clone();
                    let identity = identity.clone();
                    // A memory-write-denied bind never builds the facts extractor.
                    let facts = (!identity.memory_write_denied)
                        .then(|| facts(&identity, context))
                        .transpose();
                    let reconcile = reconcile.clone();
                    let now = now.clone();
                    let warn = journal_warn.clone();
                    let initial = initial.clone();
                    Box::pin(async move {
                        // A memory-write-denied bind journals nothing.
                        let conversation = if identity.memory_write_denied {
                            BranchConversation::default()
                        } else {
                            BranchConversation::read(context.session_manager.as_ref())
                        };
                        let mut wiring = wiring.lock().await;
                        let mut ui = NativeFooter::new(context.ui.clone());
                        wiring
                            .live_hosts
                            .insert(session.to_owned(), (api.clone(), context.ui.clone()));
                        let mut live = NativeBindLive {
                            api: maho_ext_api::ExtensionApi::new(
                                api.registered.clone(),
                                api.profile.clone(),
                                api.events.clone(),
                                api.runtime.clone(),
                            ),
                            context,
                            initial,
                            warn: warn.clone(),
                        };
                        let mut api = maho_ext_api::ExtensionApi::new(
                            api.registered.clone(),
                            api.profile.clone(),
                            api.events.clone(),
                            api.runtime.clone(),
                        );
                        // Built lazily: a memory-write-denied bind never starts the recovery work.
                        let reconcile_identity = identity.clone();
                        let runtime_dir = identity.identity_paths.runtime.clone();
                        let reaper_warn = warn.clone();
                        wiring
                            .after_bind(
                                &mut api,
                                MemoryAfterBindInput {
                                    session_id: session,
                                    identity,
                                    conversation,
                                    now_ms: now() as i64,
                                },
                                Some(&mut ui),
                                Some(&mut live),
                                move || {
                                    // The request is made at bind; the pass itself runs beside the turns.
                                    let work = reconcile(reconcile_identity);
                                    async move {
                                        // The reaper moves a torn active.lock aside first: reconciliation cannot read past it.
                                        if let Err(error) =
                                            crate::reflection_stale_active_sync::reap_before_session_reconcile(
                                                &runtime_dir,
                                                None,
                                            )
                                        {
                                            reaper_warn(&format!(
                                                "stale reflection lock reaper failed: {error}"
                                            ));
                                        }
                                        run_session_reconcile(work, reaper_warn.as_ref()).await
                                    }
                                },
                                facts?,
                                |session, error| {
                                    warn(&format!("journal reconcile failed: {session}: {error}"))
                                },
                            )
                            .await
                    })
                }),
                shutdown: std::sync::Arc::new(move |event, context, deadline| {
                    let wiring = shutdown_wiring.clone();
                    let now = shutdown_now.clone();
                    let warn = shutdown_warn.clone();
                    Box::pin(async move {
                        let maho_ext_api::ExtensionEvent::SessionShutdown(event) = event else {
                            return Err("memory shutdown hook received another event".into());
                        };
                        let reason = match event.reason {
                            maho_ext_api::SessionReason::Quit => {
                                crate::shutdown_drain::ShutdownReason::Quit
                            }
                            maho_ext_api::SessionReason::Reload => {
                                crate::shutdown_drain::ShutdownReason::Reload
                            }
                            maho_ext_api::SessionReason::New => {
                                crate::shutdown_drain::ShutdownReason::New
                            }
                            maho_ext_api::SessionReason::Resume => {
                                crate::shutdown_drain::ShutdownReason::Resume
                            }
                            maho_ext_api::SessionReason::Fork => {
                                crate::shutdown_drain::ShutdownReason::Fork
                            }
                            maho_ext_api::SessionReason::Startup => {
                                crate::shutdown_drain::ShutdownReason::Reload
                            }
                        };
                        let provenance = context.session_manager.fork_provenance();
                        if let Some(prov) = provenance {
                            wiring
                                .lock()
                                .await
                                .record_provenance(context.session_manager.session_id(), prov);
                        }
                        wiring
                            .lock()
                            .await
                            .on_session_shutdown(
                                reason,
                                context.session_manager.session_id(),
                                deadline,
                                now.as_ref(),
                                &mut |step, error| {
                                    warn(&format!(
                                        "memory shutdown {step}: {}",
                                        error.unwrap_or("deadline reached")
                                    ))
                                },
                                Some(context),
                            )
                            .await;
                        Ok(())
                    })
                }),
                clear_status: std::sync::Arc::new(|context| {
                    crate::wiring_context::StatusHandle::from_extension_ui(context.ui.clone())
                        .set_status(crate::status::MEMORY_STATUS_KEY, None);
                }),
                warn: options.warn.clone(),
            },
            register_static,
        )?;
        if !registered {
            return Ok(false);
        }
        // Pull side of the RPC bridge (pin `wiring.ts:111` registerRpc in registerStatic).
        let rpc_component = component.clone();
        let rpc_now = options.now.clone();
        // Pin `wiring.ts` registerStatic: one configured applier (people routing read from the current
        // memory settings on every call) serves the RPC and is published for the onboarding component.
        let apply_component = component.clone();
        let apply_sessions = component.clone();
        let apply_facts = crate::facts_apply_rpc::create_configured_facts_applier(
            std::sync::Arc::new(
                move || serde_json::json!({"memory":apply_component.settings().unwrap_or_default()}),
            ),
            std::sync::Arc::new(move |session| {
                apply_sessions
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(session?)?
                    .context
                    .clone()
            }),
        );
        crate::facts_apply_rpc::publish_session_facts_applier(Some(apply_facts.clone()));
        wiring.try_lock().map_err(|error|format!("memory wiring locked during registration: {error}"))?.reflection_live.register_rpc(api,std::sync::Arc::new(move||->std::collections::BTreeMap<String,crate::context::MemoryIdentityContext>{
            rpc_component.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().filter(|(_,state)|state.enabled).filter_map(|(session,state)|state.context.clone().map(|context|(session.clone(),context))).collect()
        }),std::sync::Arc::new(move||rpc_now() as i64),Some(apply_facts)).map_err(|error|error.to_string())?;
        // Owner teach/forget/correct receipts; after the static prompt handler so `applied` sees the recall.
        crate::owner_memory::register_owner_memory(api, component.clone(), options.warn.clone())
            .map_err(|error| error.to_string())?;
        let state = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
            std::path::PathBuf,
            crate::sync_runner::SyncRepoStatus,
        >::new()));
        {
            let source = state.clone();
            let read: crate::sync_status_cached::SyncStatusReader =
                std::sync::Arc::new(move |repo| {
                    source
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(repo)
                        .cloned()
                        .map(crate::sync_status_cached::report)
                });
            let mut locked = wiring
                .try_lock()
                .map_err(|_| "memory wiring busy during sync registration")?;
            locked.set_sync_status(Some(read));
            let source = state.clone();
            locked
                .reflection_live
                .rpc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sync_status = Some(std::sync::Arc::new(move |repo| {
                source
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(repo)
                    .cloned()
            }));
        }
        if let Some(runner) = component.sync_runner() {
            let wiring = wiring.clone();
            let now = options.now.clone();
            let warn = options.warn.clone();
            let (changes, received) = std::sync::mpsc::channel::<std::path::PathBuf>();
            std::thread::Builder::new()
                .name("memory-sync-surface".into())
                .spawn(move || {
                    while let Ok(repo) = received.recv() {
                        if let Err(error) = wiring
                            .blocking_lock()
                            .on_sync_status_changed(&repo, now() as i64)
                        {
                            warn(&error);
                        }
                    }
                })
                .map_err(|error| error.to_string())?;
            runner.on_change(std::sync::Arc::new(move |repo, status| {
                {
                    let mut state = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(status) = status {
                        state.insert(repo.clone(), status);
                    } else {
                        state.remove(&repo);
                    }
                }
                if changes.send(repo).is_err() {
                    eprintln!("memory sync surface receiver closed");
                }
            }));
        }
        Ok(true)
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn after_bind<F: std::future::Future<Output = ()> + Send + 'static>(
        &mut self,
        api: &mut maho_ext_api::ExtensionApi,
        input: MemoryAfterBindInput<'_>,
        ui: Option<&mut (dyn MemoryFooterUi + Send)>,
        live: Option<&mut (dyn crate::wiring_reflection_live::ReflectionBindLive + Send)>,
        reconcile: impl FnOnce() -> F,
        facts: Option<crate::facts_wiring::MemoryFactsWiringOptions>,
        warn: impl FnOnce(&str, &memory_core::journal::store::JournalError),
    ) -> Result<(), String> {
        // A memory-write-denied session keeps recall and the read-only surfaces, but feeds no
        // background work: no maintenance, recovery, journal, facts extraction (`crate::write_policy`).
        let denied = input.identity.memory_write_denied;
        // A rebind retires the previous binding's pass (pin `wiring.ts` afterBind retireSessionReconcile).
        self.retire_session_reconcile(input.session_id);
        self.runtime
            .contexts
            .insert(input.session_id.into(), input.identity.clone());
        self.reflection_live.attach(input.session_id);
        if !denied {
            self.maintenance.schedule(input.identity.clone());
        }
        // The filesystem policy is not registered here: the host composes it before session_start,
        // so it is registered once at load (`MemoryComponent::register`) and reads this binding per call.
        if denied {
            return self.reflection_live.bind(
                input.session_id,
                input.identity,
                api,
                input.now_ms,
                ui.map(|ui| ui as &mut dyn MemoryFooterUi),
                live.map(|live| live as &mut dyn crate::wiring_reflection_live::ReflectionBindLive),
            );
        }
        let facts =
            facts.ok_or("memory facts wiring options are missing for a write-enabled bind")?;
        // Session-start reconciliation runs once per session, beside the turns: never awaited here nor
        // by a turn end (#12355). A holder that dies after it is only recoverable from a later turn,
        // which is what `recover_stale_holder_after_turn` does.
        self.start_session_reconcile(input.session_id, reconcile);
        if !input.conversation.is_empty() {
            self.runtime
                .journal_wiring_for(&input.identity)
                .reconcile_session(Some(input.session_id), input.conversation, warn)
                .map_err(|error| error.to_string())?;
        }
        self.runtime
            .facts_wiring_for(&input.identity, || facts)
            .reconcile_extractor_for(Some(input.session_id));
        self.reflection_live.bind(
            input.session_id,
            input.identity,
            api,
            input.now_ms,
            ui.map(|ui| ui as &mut dyn MemoryFooterUi),
            live.map(|live| live as &mut dyn crate::wiring_reflection_live::ReflectionBindLive),
        )
    }
    /// Starts the session's identity-wide recovery pass beside its turns (pin `wiring.ts`
    /// startSessionReconcile): once per session; it marks the session reconciled only while it is still
    /// the session's current pass, so a retired pass marks nothing.
    fn start_session_reconcile<F: std::future::Future<Output = ()> + Send + 'static>(
        &mut self,
        session: &str,
        reconcile: impl FnOnce() -> F,
    ) {
        let Some(task) = self.user_activity.begin_reconcile(session) else {
            return;
        };
        let work = reconcile();
        let activity = self.user_activity.clone();
        let owner = session.to_owned();
        let done = tokio::spawn(async move {
            if activity.is_reconciling(&owner, task) {
                work.await;
            }
            activity.finish_reconcile(&owner, task);
        });
        self.session_reconciles.insert(session.to_owned(), done);
    }
    /// Retires the session's recovery pass (pin `wiring.ts` retireSessionReconcile): its completion no
    /// longer marks the session reconciled. The pass takes no abort signal in this port, so it is
    /// detached rather than torn mid-transition; the returned handle lets the shutdown drain await it.
    fn retire_session_reconcile(&mut self, session: &str) -> Option<tokio::task::JoinHandle<()>> {
        let done = self.session_reconciles.remove(session)?;
        self.user_activity.abandon_reconcile(session);
        Some(done)
    }
    pub fn flush_skills_usage(
        &mut self,
        now: &dyn Fn() -> String,
        aborted: Option<&dyn Fn() -> bool>,
        warn: &dyn Fn(&str),
    ) {
        for tracker in self
            .skills_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values_mut()
        {
            if aborted.is_some_and(|aborted| aborted()) {
                return;
            }
            tracker.flush(now, aborted, warn);
        }
    }
    pub fn clear_status(&mut self) {
        self.reflection_live.clear_status();
    }
    /// Launch hook (pin `wiring-reflection-live.ts` onReflectionLaunched). Returns true when the
    /// caller must start the footer ticker via [`spawn_footer_ticker`].
    pub fn on_reflection_launched(
        &mut self,
        identity: &str,
        run: &str,
        details: crate::status_active_runs::ActiveReflectionRunDetails,
        now: i64,
        warn: &dyn Fn(&str),
    ) -> bool {
        let conversations = details.conversation_ids.clone();
        let run_id = run.to_owned();
        let identity = identity.to_owned();
        // An unscoped run paints for the identity's bound sessions; a scoped run only for the
        // sessions it reads.
        let sessions: Vec<String> = if conversations.is_empty() {
            self.sessions_for(&identity)
        } else {
            conversations
        };
        self.reflection_live
            .active_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .start(&identity, &run_id, details);
        let mut api = None;
        for session in &sessions {
            let Some((session_api, ui)) = self.live_hosts.get(session).cloned() else {
                continue;
            };
            api = Some(session_api);
            let context = self.runtime.resolve_context(session).cloned();
            self.reflection_live.footer.activate(
                context.as_ref(),
                Some(session),
                &run_id,
                now,
                Some(&mut NativeFooter::new(ui)),
            );
        }
        if let Some(api) = api
            && let Err(error) = self.reflection_live.sync_rpc(&api, now)
        {
            warn(&format!("memory rpc sync failed: {error}"));
        }
        let start = self.reflection_live.footer.is_animating() && !self.footer_ticker;
        if start {
            self.footer_ticker = true;
        }
        start
    }
    /// Live completion hook (pin `wiring-reflection-live.ts` onLiveReflectionCompleted).
    pub fn on_live_reflection_completed(
        &mut self,
        identity: &str,
        run: &str,
        now: i64,
    ) -> Result<(), String> {
        let identity = identity.to_owned();
        let run_id = run.to_owned();
        let sessions: Vec<String> = {
            let mut runs = self
                .reflection_live
                .active_runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let conversations = runs
                .current(&identity)
                .filter(|active| active.run_id == run_id)
                .map(|active| active.details.conversation_ids.clone())
                .unwrap_or_default();
            runs.settle(&identity, &run_id);
            if conversations.is_empty() {
                self.sessions_for(&identity)
            } else {
                conversations
            }
        };
        let mut api = None;
        for session in &sessions {
            let Some((session_api, ui)) = self.live_hosts.get(session).cloned() else {
                self.reflection_live.footer.stop_session(session);
                continue;
            };
            api = Some(session_api);
            let context = self.runtime.resolve_context(session).cloned();
            self.reflection_live.footer.settle(
                context.as_ref(),
                Some(session),
                &run_id,
                now,
                Some(&mut NativeFooter::new(ui)),
            );
        }
        match api {
            Some(api) => self.reflection_live.sync_rpc(&api, now),
            None => Ok(()),
        }
    }
    /// The bound sessions that resolve this identity, for runs that recorded no conversations.
    fn sessions_for(&self, identity: &str) -> Vec<String> {
        self.live_hosts
            .keys()
            .filter(|session| {
                self.runtime
                    .resolve_context(session)
                    .is_some_and(|context| context.identity == identity)
            })
            .cloned()
            .collect()
    }
    /// Memory-write hook (pin `wiring.ts:133` onMemoryWrite: reflectionLive.syncRpc).
    pub fn sync_rpc(&mut self, now: i64) -> Result<(), String> {
        let Some((api, _)) = self.live_hosts.values().next().cloned() else {
            return Ok(());
        };
        self.reflection_live.sync_rpc(&api, now)
    }
    /// Installs the sync-status reader the footer, the notices and [`Self::on_sync_status_changed`] read.
    pub fn set_sync_status(
        &mut self,
        sync_status: Option<crate::sync_status_cached::SyncStatusReader>,
    ) {
        self.seams.sync_status = sync_status.clone();
        self.reflection_live.set_sync_status(sync_status);
    }
    /// A repository's sync failure appeared, changed kind or cleared: redraw the footer and tell the person.
    ///
    /// Only the active session's repository redraws a footer or pushes the desktop snapshot; any other
    /// repository still feeds the notifier, so its notice state follows every transition.
    pub fn on_sync_status_changed(
        &mut self,
        repo: &std::path::Path,
        now: i64,
    ) -> Result<(), String> {
        let session = self.reflection_live.session().map(str::to_owned);
        let active_repo = session
            .as_deref()
            .and_then(|session| self.runtime.resolve_context(session))
            .map(|context| context.identity_paths.repo.as_path() == repo)
            .unwrap_or(false);
        let host = session
            .as_deref()
            .and_then(|session| self.live_hosts.get(session).cloned());
        let notice = if active_repo {
            host.as_ref().map(|(_, ui)| NativeSyncNotice(ui.clone()))
        } else {
            None
        };
        let notifier = self.reflection_live.sync_notifier.clone();
        let mut apply = || -> Result<(), String> {
            let (Some((api, ui)), Some(session)) = (host.as_ref(), session.as_deref()) else {
                return Ok(());
            };
            // Redrawing the footer and pushing the desktop snapshot is exactly what a settle does.
            self.reflection_live.on_settled(
                session,
                api,
                now,
                Some(&mut NativeFooter::new(ui.clone())),
            )
        };
        crate::sync_status_cached::deliver_sync_status_change(
            crate::sync_status_cached::SyncStatusChange {
                repo,
                is_active_repo: active_repo,
                notifier: notifier.as_deref(),
                ui: notice
                    .as_ref()
                    .map(|notice| notice as &dyn crate::sync_status_cached::SyncNoticeUi),
                apply: &mut apply,
            },
        )
    }
    /// Settles a reflection holder that provably died after this session's initial reconciliation (#10377).
    ///
    /// Each later turn settles such a holder once and reports a holder whose liveness cannot be proven
    /// once per session and run; a live owner is never disturbed.
    pub fn recover_stale_holder_after_turn(
        &mut self,
        session: &str,
        identity: &crate::context::MemoryIdentityContext,
    ) {
        let _ = self.recover_stale_holder_after_turn_observed(session, identity, None);
    }
    /// Observer-aware recovery: the attempted holder is recorded only after the recovery succeeded and
    /// the session's identity context is unchanged, so an aborted or stale pass is retried next turn.
    pub fn recover_stale_holder_after_turn_observed(
        &mut self,
        session: &str,
        identity: &crate::context::MemoryIdentityContext,
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<(), String> {
        use crate::worker::run_liveness::throw_if_aborted;
        if !self.user_activity.has(session) || !self.user_activity.has_reconciled(session) {
            return Ok(());
        }
        let reconcile_runs = self.seams.reconcile_runs.clone();
        if reconcile_runs.is_none() {
            return Ok(());
        }
        // A holder that one reconciliation could not release is reported, not reconciled every turn.
        let known = self.stale_holder_reconciles.clone();
        let attempted_key: std::cell::RefCell<Option<String>> = Default::default();
        let should_reconcile = |run_id: &str| {
            if throw_if_aborted(signal).is_err() {
                return false;
            }
            let key = format!("{session}:{run_id}");
            if known.contains(&key) {
                return false;
            }
            *attempted_key.borrow_mut() = Some(key);
            true
        };
        let reconcile = || reconcile_runs.as_ref().expect("checked reconcile seam")(identity);
        let recovery = crate::reflection_stale_active_sync::recover_stale_reflection_holder(
            crate::reflection_stale_active_sync::StaleHolderRecoveryInput {
                reflection_dir: &identity.identity_paths.reflection,
                reconcile: &reconcile,
                seams: None,
                should_reconcile: Some(&should_reconcile),
            },
        );
        throw_if_aborted(signal)?;
        if self
            .runtime
            .resolve_context(session)
            .map(|current| &current.binding)
            != Some(&identity.binding)
        {
            return Ok(());
        }
        if let Some(key) = attempted_key.into_inner() {
            self.stale_holder_reconciles.insert(key);
        }
        let (Some(notice), Some(run_id)) = (recovery.notice, recovery.verdict.run_id()) else {
            return Ok(());
        };
        let key = format!("{session}:{run_id}");
        if !self.stale_lock_notices_shown.insert(key) {
            return Ok(());
        }
        if let Some((_, ui)) = self.live_hosts.get(session).cloned() {
            ui.notify(&notice, maho_ext_api::NotificationType::Warning);
        }
        Ok(())
    }
    pub fn record_provenance(&mut self, session: &str, provenance: maho_ext_api::ForkProvenance) {
        self.provenance_by_session
            .insert(session.to_owned(), provenance);
    }
    pub fn on_settled(
        &mut self,
        session: &str,
        entries: &[serde_json::Value],
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
        warn: impl FnOnce(&str, &memory_core::journal::store::JournalError),
    ) -> Result<(), String> {
        self.on_settled_with_provenance(session, entries, api, now, ui, warn)
    }
    pub fn on_settled_with_provenance(
        &mut self,
        session: &str,
        entries: &[serde_json::Value],
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
        warn: impl FnOnce(&str, &memory_core::journal::store::JournalError),
    ) -> Result<(), String> {
        self.on_settled_observed(session, entries.into(), api, now, ui, None, warn)
    }
    /// Whether a settle of `session` journals its messages.
    fn journals_session(&self, session: &str) -> bool {
        self.runtime
            .resolve_context(session)
            .is_some_and(|identity| !identity.memory_write_denied)
    }
    /// Settle-time wiring under a settle observer's signal: journal reconcile, facts enqueue,
    /// stale-holder recovery and the status sync stop once it aborts, and each later step is skipped
    /// when the session's identity context changed meanwhile.
    #[allow(clippy::too_many_arguments)]
    pub fn on_settled_observed(
        &mut self,
        session: &str,
        conversation: BranchConversation,
        api: &maho_ext_api::ExtensionApi,
        now: i64,
        ui: Option<&mut dyn MemoryFooterUi>,
        signal: Option<&maho_ext_api::AbortSignal>,
        warn: impl FnOnce(&str, &memory_core::journal::store::JournalError),
    ) -> Result<(), String> {
        use crate::worker::run_liveness::throw_if_aborted;
        let Some(identity) = self.runtime.resolve_context(session).cloned() else {
            return Ok(());
        };
        let still_bound = |wiring: &Self| {
            wiring
                .runtime
                .resolve_context(session)
                .map(|current| &current.binding)
                == Some(&identity.binding)
        };
        // A holder that died after this session reconciled would keep the reflection lock for good, so each
        // later settled turn settles a provably dead one before anything else queues behind it.
        // The settle tail (status sync below) runs whatever this block does: a reconcile that fails
        // or is aborted must not skip it (#15915, upstream `finally` checkAfterSettle parity).
        let settle_result = (|| -> Result<(), String> {
            self.recover_stale_holder_after_turn_observed(session, &identity, signal)?;
            if !conversation.is_empty() && !identity.memory_write_denied {
                self.runtime
                    .journal_wiring_for(&identity)
                    .reconcile_session_with_signal(Some(session), conversation, signal, warn)
                    .map_err(|error| error.to_string())?;
                throw_if_aborted(signal)?;
                if !still_bound(self) {
                    return Ok(());
                }
                if let Some(facts) = self.runtime.existing_facts_wiring(&identity.identity) {
                    if let Some(prov) = self.provenance_by_session.get(session) {
                        facts.set_provenance(session, Some(prov.clone()));
                    }
                    let facts_signal =
                        signal.map(|_| memory_core::facts::queue::FactsAbortSignal::new());
                    if let (Some(source), Some(target)) = (signal, &facts_signal)
                        && source.is_aborted()
                    {
                        target.abort();
                    }
                    facts.on_settled_with_signal(session, facts_signal.as_ref());
                }
            }
            throw_if_aborted(signal)?;
            Ok(())
        })();
        if !still_bound(self) {
            return settle_result;
        }
        // The status sync runs in a finally-like position: it is reached even when the reconcile
        // above was aborted or failed, and its own result is the settle's result when the earlier
        // block already succeeded.
        let live_result = self
            .reflection_live
            .on_settled_observed(session, api, now, ui, signal);
        match (settle_result, live_result) {
            (Ok(()), live) => live,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(live_error)) => Err(format!("{error}; {live_error}")),
        }
    }
    pub fn shutdown(&mut self, session: &str) {
        let identity = self
            .runtime
            .resolve_context(session)
            .map(|context| context.identity.clone());
        self.reflection_live.shutdown(identity.as_deref());
    }
    /// Drops the session's bound context so later settles resolve nothing (pin `wiring-runtime.ts:51-52`).
    pub fn unbind(&mut self, session: &str) {
        let bound = self.runtime.resolve_context(session).cloned();
        if let Some(context) = &bound
            && let Some(journal_wiring) = self.runtime.existing_journal_wiring(&context.identity)
        {
            journal_wiring.release(session);
        }
        let identity = bound.map(|context| context.identity);
        if let Some(identity) = identity
            && let Some(facts) = self.runtime.existing_facts_wiring(&identity)
        {
            facts.set_provenance(session, None);
        }
        // A rebound or closed session's recovery pass is retired, never joined here.
        self.retire_session_reconcile(session);
        self.runtime.contexts.remove(session);
        self.live_hosts.remove(session);
        self.reflection_live.footer.stop_session(session);
        self.reflection_live.unbind(session);
        self.user_activity.reset(session);
        self.provenance_by_session.remove(session);
    }
    pub async fn on_session_shutdown(
        &mut self,
        reason: crate::shutdown_drain::ShutdownReason,
        session: &str,
        deadline: f64,
        now: &(dyn Fn() -> f64 + Sync),
        warn: &mut (dyn FnMut(&str, Option<&str>) + Send),
        event_ctx: Option<&maho_ext_api::ExtensionContext>,
    ) {
        // Retire the detached recovery pass first (#12355); the drain below lets a transition it admitted finish.
        let reconciling = self.retire_session_reconcile(session);
        // Launch the shutdown reflection with the CURRENT session context (#7114): when this
        // session is the last outstanding bind, the shutdown event's ctx becomes the live one,
        // so evaluators read its model registry/session instead of a stale predecessor's.
        if self.reflection_live.retire(session)
            && let Some(context) = event_ctx
        {
            self.runtime.set_last_event_context(Some(context));
        }
        // A memory-write-denied session runs no shutdown evaluator (the shutdown dream): closing it
        // never reserves nor launches memory work (`crate::write_policy`).
        let denied = self
            .runtime
            .resolve_context(session)
            .is_some_and(|context| context.memory_write_denied);
        // Upstream `onSessionShutdown` calls `w.dispose()` synchronously and never awaits `settled()`: an in-flight
        // maintenance run is cancelled and winds down in the background instead of being joined on the shutdown path.
        self.maintenance.dispose();
        // pin `wiring-shutdown.ts` work settle: the retired recovery pass may be finishing a durable transition
        // it already admitted, so the drain lets it finish; a pass that outlives the deadline is left running.
        if let Some(reconciling) = reconciling {
            let remaining =
                std::time::Duration::try_from_secs_f64((deadline - now()).max(0.0) / 1000.0)
                    .unwrap_or(std::time::Duration::MAX);
            match tokio::time::timeout(remaining, reconciling).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn("reconcile-settle", Some(&error.to_string())),
                Err(_) => warn("reconcile-settle", None),
            }
        }
        // pin `wiring.ts` raceDetached "recall-store-settle": after "status-settle", before the reflection-live shutdown,
        // so the recall term-store save finishes. A save that outlives the deadline is left running.
        if let Some(settle) = self.seams.recall_store_settle.clone() {
            let remaining =
                std::time::Duration::try_from_secs_f64((deadline - now()).max(0.0) / 1000.0)
                    .unwrap_or(std::time::Duration::MAX);
            let work = tokio::task::spawn_blocking(move || settle());
            if tokio::time::timeout(remaining, work).await.is_err() {
                warn("recall-store-settle", None);
            }
        }
        self.shutdown(session);
        let identity = self
            .runtime
            .resolve_context(session)
            .map(|context| context.identity.clone());
        if let Some(identity) = identity
            && let Some(facts) = self.runtime.existing_facts_wiring(&identity)
        {
            facts.cancel_active().await;
        }
        let evaluators = if denied {
            Vec::new()
        } else {
            std::mem::take(&mut self.evaluators)
        };
        let evaluators = {
            let mut drain = crate::shutdown_drain::create_shutdown_drain(MemoryShutdownSteps {
                wiring: self,
                now,
            });
            for evaluator in evaluators {
                drain.register_evaluator(evaluator);
            }
            drain.run(reason, session, deadline, now, warn).await;
            std::mem::take(&mut drain.evaluators)
        };
        if !denied {
            self.evaluators = evaluators;
        }
        self.unbind(session);
    }
    pub fn register_shutdown_evaluator(
        &mut self,
        evaluator: Box<dyn crate::shutdown_drain::ShutdownEvaluator>,
    ) {
        self.evaluators.push(evaluator);
    }
    pub fn register_dream_triggers(
        &mut self,
        api: &mut maho_ext_api::ExtensionApi,
        dream: std::sync::Arc<crate::dream_trigger::DreamTriggerWiring>,
    ) {
        dream.register(api);
        self.register_shutdown_evaluator(dream.shutdown_evaluator());
    }
}
struct MemoryShutdownSteps<'a> {
    wiring: &'a mut MemoryWiring,
    now: &'a (dyn Fn() -> f64 + Sync),
}
impl crate::shutdown_drain::ShutdownDrainSteps for MemoryShutdownSteps<'_> {
    fn flush_journal<'a>(
        &'a mut self,
        session: &'a str,
        signal: crate::shutdown_drain::ShutdownSignal,
    ) -> crate::shutdown_drain::ShutdownWork<'a> {
        Box::pin(async move {
            let Some(identity) = self
                .wiring
                .runtime
                .resolve_context(session)
                .filter(|context| !context.memory_write_denied)
                .cloned()
            else {
                return Ok(());
            };
            self.wiring
                .runtime
                .journal_wiring_for(&identity)
                .journal_for(session)
                .flush(Some(&|| signal.aborted()))
                .map_err(|error| error.to_string())
        })
    }
    fn enqueue_final_delta<'a>(
        &'a mut self,
        session: &'a str,
        signal: crate::shutdown_drain::ShutdownSignal,
    ) -> crate::shutdown_drain::ShutdownWork<'a> {
        Box::pin(async move {
            if signal.aborted() {
                return Ok(());
            }
            let Some(identity) = self
                .wiring
                .runtime
                .resolve_context(session)
                .filter(|context| !context.memory_write_denied)
                .map(|context| context.identity.clone())
            else {
                return Ok(());
            };
            let provenance = self.wiring.provenance_by_session.get(session).cloned();
            if let Some(facts) = self.wiring.runtime.existing_facts_wiring(&identity) {
                if let Some(prov) = provenance {
                    facts.set_provenance(session, Some(prov));
                }
                facts.enqueue_settled(session, Some(signal.facts_signal()));
            }
            Ok(())
        })
    }
    fn flush_skills_usage<'a>(
        &'a mut self,
        _: &'a str,
        signal: crate::shutdown_drain::ShutdownSignal,
    ) -> crate::shutdown_drain::ShutdownWork<'a> {
        Box::pin(async move {
            let now = chrono::DateTime::from_timestamp_millis((self.now)() as i64)
                .ok_or("Invalid shutdown clock")?
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let failure = std::cell::RefCell::new(None);
            self.wiring.flush_skills_usage(
                &|| now.clone(),
                Some(&|| signal.aborted()),
                &|message| {
                    *failure.borrow_mut() = Some(message.to_owned());
                },
            );
            failure.into_inner().map_or(Ok(()), Err)
        })
    }
    fn launch_facts<'a>(
        &'a mut self,
        session: &'a str,
        signal: crate::shutdown_drain::ShutdownSignal,
    ) -> crate::shutdown_drain::ShutdownWork<'a> {
        Box::pin(async move {
            if signal.aborted() {
                return Ok(());
            }
            let Some(identity) = self
                .wiring
                .runtime
                .resolve_context(session)
                .filter(|context| !context.memory_write_denied)
                .map(|context| context.identity.clone())
            else {
                return Ok(());
            };
            if let Some(facts) = self.wiring.runtime.existing_facts_wiring(&identity) {
                facts
                    .launch_if_threshold_met(Some(signal.facts_signal()))
                    .await;
            }
            Ok(())
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Evaluator(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl crate::shutdown_drain::ShutdownEvaluator for Evaluator {
        fn evaluate<'a>(
            &'a mut self,
            input: crate::shutdown_drain::ShutdownEvaluatorInput<'a>,
        ) -> crate::shutdown_drain::ShutdownWork<'a> {
            Box::pin(async move {
                assert_eq!(input.reason, crate::shutdown_drain::ShutdownReason::Quit);
                assert_eq!(input.session_id, "session");
                assert!(!input.signal.aborted());
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
    }
    #[tokio::test]
    async fn registered_evaluator_survives_reload_and_runs_on_each_quit() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring.register_shutdown_evaluator(Box::new(Evaluator(calls.clone())));
        wiring
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Reload,
                "session",
                1500.0,
                &|| 0.0,
                &mut |step, error| panic!("{step}: {error:?}"),
                None,
            )
            .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        for count in 1..=2 {
            wiring
                .on_session_shutdown(
                    crate::shutdown_drain::ShutdownReason::Quit,
                    "session",
                    1500.0,
                    &|| 0.0,
                    &mut |step, error| panic!("{step}: {error:?}"),
                    None,
                )
                .await;
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), count);
        }
    }
    #[tokio::test]
    async fn a_denied_session_shutdown_runs_no_evaluator_and_keeps_them_for_the_owner() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring.register_shutdown_evaluator(Box::new(Evaluator(calls.clone())));
        let denied = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        )
        .with_memory_write_denied(true);
        wiring.runtime.contexts.insert("denied".into(), denied);
        wiring
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Quit,
                "denied",
                1500.0,
                &|| 0.0,
                &mut |step, error| panic!("{step}: {error:?}"),
                None,
            )
            .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "closing a denied session launches no shutdown dream"
        );
        assert!(wiring.runtime.resolve_context("denied").is_none());
        // Positive control: the evaluator is retained and still runs for the next (owner) session.
        wiring
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Quit,
                "session",
                1500.0,
                &|| 0.0,
                &mut |step, error| panic!("{step}: {error:?}"),
                None,
            )
            .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn registered_dream_triggers_run_shutdown_dream_only_on_quit() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen = calls.clone();
        let dream = std::sync::Arc::new(crate::dream_trigger::DreamTriggerWiring::new(
            crate::dream_trigger::DreamTriggerOptions {
                resolve_session: std::sync::Arc::new(|_| None),
                resolve_active_session: std::sync::Arc::new(|| None),
                resolve_settings: std::sync::Arc::new(|_| Default::default()),
                launch: std::sync::Arc::new(move |session, origin, request, signal| {
                    seen.lock()
                        .unwrap()
                        .push((session, origin, request.deadline_at, signal));
                    Box::pin(async {
                        Ok(crate::dream_trigger::DreamFireOutcome::Fired {
                            run_id: "run".into(),
                            status: "active".into(),
                        })
                    })
                }),
                warn: std::sync::Arc::new(|error| panic!("{error}")),
            },
        ));
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        wiring.register_dream_triggers(&mut api, dream);
        assert!(
            api.registered
                .handlers
                .contains_key(&maho_ext_api::EventKind::SessionAbort)
        );
        wiring
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Reload,
                "session",
                1500.0,
                &|| 0.0,
                &mut |step, error| panic!("{step}: {error:?}"),
                None,
            )
            .await;
        assert!(calls.lock().unwrap().is_empty());
        wiring
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Quit,
                "session",
                1500.0,
                &|| 0.0,
                &mut |step, error| panic!("{step}: {error:?}"),
                None,
            )
            .await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "session");
        assert_eq!(calls[0].1, memory_core::reflection::DreamOrigin::Shutdown);
        assert_eq!(calls[0].2, Some(1500.0));
        assert!(calls[0].3.as_ref().unwrap().is_aborted());
    }
    #[tokio::test]
    async fn bind_starts_the_reconcile_before_journal_and_facts_without_registering_a_policy() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let entries = vec![
            serde_json::json!({"type":"message","id":"one","message":{"role":"user","content":"hello"}}),
        ];
        let facts = crate::facts_wiring::MemoryFactsWiringOptions {
            identity: "agent".into(),
            identity_paths: paths.clone(),
            facts_enabled: Box::new(|| false),
            debounce_settles: Box::new(|| 4),
            extractor: None,
            now: None,
            warn: std::sync::Arc::new(|message| panic!("{message}")),
        };
        let requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        wiring
            .after_bind(
                &mut api,
                MemoryAfterBindInput {
                    session_id: "session",
                    identity,
                    conversation: (&entries).into(),
                    now_ms: 0,
                },
                None,
                None,
                {
                    let requested = requested.clone();
                    let transcripts = paths.transcripts.join("session");
                    move || {
                        assert!(!transcripts.exists());
                        requested.store(true, std::sync::atomic::Ordering::SeqCst);
                        async {}
                    }
                },
                Some(facts),
                |_, error| panic!("{error}"),
            )
            .await
            .unwrap();
        assert!(api.registered.filesystem_policies.is_empty());
        assert!(wiring.runtime.resolve_context("session").is_some());
        assert!(paths.transcripts.join("session").exists());
        assert!(!paths.repo.exists());
        assert!(requested.load(std::sync::atomic::Ordering::SeqCst));
        // The pass runs beside the session; once it finishes the session counts as reconciled.
        let done = wiring.session_reconciles.remove("session").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        assert!(wiring.user_activity.has_reconciled("session"));
    }
    #[tokio::test]
    async fn settled_reconciles_journal_before_facts_delta_and_empty_branch_does_not_enqueue() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring
            .runtime
            .contexts
            .insert("session".into(), identity.clone());
        wiring.runtime.facts_wiring_for(&identity, || {
            crate::facts_wiring::MemoryFactsWiringOptions {
                identity: "agent".into(),
                identity_paths: paths.clone(),
                facts_enabled: Box::new(|| true),
                debounce_settles: Box::new(|| 4),
                extractor: None,
                now: Some(std::sync::Arc::new(|| 0)),
                warn: std::sync::Arc::new(|error| panic!("{error}")),
            }
        });
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        wiring
            .on_settled("session", &[], &api, 0, None, |_, error| panic!("{error}"))
            .unwrap();
        assert!(!paths.transcripts.join("session").exists());
        let entries = vec![
            serde_json::json!({"type":"message","id":"user","message":{"role":"user","content":"question"}}),
            serde_json::json!({"type":"message","id":"assistant","message":{"role":"assistant","content":"answer"}}),
        ];
        wiring
            .on_settled("session", &entries, &api, 0, None, |_, error| {
                panic!("{error}")
            })
            .unwrap();
        let pending = wiring
            .runtime
            .existing_facts_wiring("agent")
            .unwrap()
            .reconcile_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].conversation_id, "session");
        wiring
            .on_settled("session", &entries, &api, 0, None, |_, error| {
                panic!("{error}")
            })
            .unwrap();
        assert_eq!(
            wiring
                .runtime
                .existing_facts_wiring("agent")
                .unwrap()
                .reconcile_pending()
                .len(),
            1
        );
    }

    struct SettleFixture {
        wiring: MemoryWiring,
        identity: crate::context::MemoryIdentityContext,
        api: maho_ext_api::ExtensionApi,
        /// Every `senpi:extension-rpc-event` the settle tail publishes (one per reached RPC sync).
        published: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        _subscription: maho_ext_api::BusSubscription,
    }

    fn settle_fixture(root: &std::path::Path) -> SettleFixture {
        let paths = memory_core::identity::layout::build_identity_paths(root, "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring
            .runtime
            .contexts
            .insert("session".into(), identity.clone());
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", root.into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        wiring
            .reflection_live
            .bind("session", identity.clone(), &api, 0, None, None)
            .unwrap();
        wiring.reflection_live.rpc.lock().unwrap().attach("session");
        wiring.reflection_live.rpc.lock().unwrap().subscribe();
        let published = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = published.clone();
        let subscription = api.events.on(
            "senpi:extension-rpc-event",
            std::sync::Arc::new(move |event: &serde_json::Value| {
                capture.lock().unwrap().push(event.clone())
            }),
        );
        SettleFixture {
            wiring,
            identity,
            api,
            published,
            _subscription: subscription,
        }
    }

    fn settle_entries() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"type":"message","id":"user","message":{"role":"user","content":"question"}}),
            serde_json::json!({"type":"message","id":"assistant","message":{"role":"assistant","content":"answer"}}),
        ]
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_reconcile_still_runs_the_settle_tail_and_returns_the_reconcile_error() {
        // Given: a bound session whose transcripts root is a file, so the journal reconcile fails.
        let root = tempfile::tempdir().unwrap();
        let SettleFixture {
            mut wiring,
            identity,
            api,
            published,
            _subscription,
        } = settle_fixture(root.path());
        let transcripts = identity.identity_paths.transcripts.clone();
        if transcripts.exists() {
            std::fs::remove_dir_all(&transcripts).unwrap();
        }
        std::fs::write(&transcripts, "not a directory").unwrap();
        let expected = format!(
            "I/O error: {}",
            std::fs::create_dir_all(transcripts.join("session")).unwrap_err()
        );
        // When
        let result = wiring.on_settled_observed(
            "session",
            (&settle_entries()).into(),
            &api,
            0,
            None,
            None,
            |_, error| panic!("{error}"),
        );
        // Then: the reconcile error is returned unchanged, and the settle tail still published.
        assert_eq!(result, Err(expected));
        let published = published.lock().unwrap();
        assert_eq!(published.len(), 1, "{published:?}");
        assert_eq!(
            published[0]["name"],
            crate::memory_rpc_bridge::MEMORY_UPDATED_RPC_EVENT
        );
    }

    #[test]
    fn an_aborted_settle_still_runs_the_tail_and_combines_both_errors() {
        // Given: a bound session settled under an already-aborted observer signal.
        let root = tempfile::tempdir().unwrap();
        let SettleFixture {
            mut wiring,
            api,
            published,
            _subscription,
            ..
        } = settle_fixture(root.path());
        let signal = maho_ext_api::AbortSignal::default();
        signal.abort();
        // When
        let result = wiring.on_settled_observed(
            "session",
            (&settle_entries()).into(),
            &api,
            0,
            None,
            Some(&signal),
            |_, error| panic!("{error}"),
        );
        // Then: the reconcile abort and the tail's own abort are both reported, and the aborted
        // tail publishes nothing.
        let aborted = crate::worker::run_liveness::OBSERVATION_ABORTED;
        assert_eq!(result, Err(format!("{aborted}; {aborted}")));
        assert!(published.lock().unwrap().is_empty());
    }

    #[test]
    fn unbind_releases_the_resident_journal_and_a_rebind_reloads_it_from_disk() {
        // Given: a bound session whose settle reconciled two rows into a resident journal.
        let root = tempfile::tempdir().unwrap();
        let SettleFixture {
            mut wiring,
            identity,
            api,
            _subscription,
            ..
        } = settle_fixture(root.path());
        wiring
            .on_settled("session", &settle_entries(), &api, 0, None, |_, error| {
                panic!("{error}")
            })
            .unwrap();
        assert!(
            wiring
                .runtime
                .existing_journal_wiring("agent")
                .unwrap()
                .is_resident("session")
        );
        // When
        wiring.unbind("session");
        // Then: the cached journal is gone, and a rebind reads the rows back from disk.
        assert!(
            !wiring
                .runtime
                .existing_journal_wiring("agent")
                .unwrap()
                .is_resident("session")
        );
        wiring
            .runtime
            .contexts
            .insert("session".into(), identity.clone());
        let rows = wiring
            .runtime
            .journal_wiring_for(&identity)
            .journal_for("session")
            .read_entries()
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn unbinding_a_session_that_never_journaled_creates_no_journal_wiring() {
        let root = tempfile::tempdir().unwrap();
        let SettleFixture {
            mut wiring,
            _subscription,
            ..
        } = settle_fixture(root.path());
        wiring.unbind("session");
        assert!(wiring.runtime.existing_journal_wiring("agent").is_none());
    }

    struct BranchSession(Vec<maho_ext_api::SessionEntry>);
    impl maho_ext_api::ToolSessionManager for BranchSession {
        fn session_id(&self) -> &str {
            "session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for BranchSession {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    /// Runs the registered `agent_settled` handler once under `observer`; returns the transcript dir.
    async fn settle_under_observer(
        observer: maho_ext_api::SettleObserver,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        Result<maho_ext_api::EventResult, maho_ext_api::ExtensionFailure>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring.runtime.contexts.insert("session".into(), identity);
        let new_api = || {
            maho_ext_api::ExtensionApi::new(
                maho_ext_api::LoadedExtension::new(
                    "memory",
                    Default::default(),
                    Default::default(),
                ),
                Default::default(),
                Default::default(),
                Default::default(),
            )
        };
        let mut api = new_api();
        register_settled_handler(
            &mut api,
            std::sync::Arc::new(tokio::sync::Mutex::new(wiring)),
            std::sync::Arc::new(new_api()),
            std::sync::Arc::new(|| 0.0),
            std::sync::Arc::new(|message: &str| panic!("{message}")),
        );
        let entry = |id: &str, role: &str| maho_ext_api::SessionEntry {
            id: id.into(),
            parent_id: None,
            timestamp: "2026-01-01T00:00:00.000Z".into(),
            kind: "message".into(),
            data: serde_json::json!({"type":"message","id":id,"message":{"role":role,"content":id}}),
        };
        let mut context = crate::commands::test_support::extension_context(Default::default());
        context.session_manager = std::sync::Arc::new(BranchSession(vec![
            entry("user", "user"),
            entry("assistant", "assistant"),
        ]));
        let handler = api.registered.handlers[&maho_ext_api::EventKind::AgentSettled][0].clone();
        let result = maho_ext_api::with_settle_observer(observer, async {
            handler(
                &mut maho_ext_api::ExtensionEvent::AgentSettled {
                    fallback_exhausted: None,
                },
                &context,
            )
            .await
        })
        .await;
        (root, paths.transcripts.join("session"), result)
    }
    #[tokio::test]
    async fn settled_handler_names_the_journal_phase_and_reconciles_under_a_live_observer() {
        let controller = maho_ai::utils::abort::AbortController::new();
        let observer = maho_ext_api::SettleObserver::new(controller.signal(), "onSettled");
        let (_root, transcripts, result) = settle_under_observer(observer.clone()).await;
        assert!(result.is_ok());
        assert!(transcripts.exists());
        assert_eq!(observer.hook_label(), "onSettled.journal.reconcileSession");
    }
    /// A session whose messages may be counted but not read.
    struct UnreadBranch;
    impl maho_ext_api::ToolSessionManager for UnreadBranch {
        fn session_id(&self) -> &str {
            "session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for UnreadBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            panic!("read the history")
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            panic!("read the branch")
        }
        fn get_branch_tail(
            &self,
            _: usize,
            _: &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> (usize, Vec<maho_ext_api::SessionEntry>) {
            (2, Vec::new())
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[tokio::test]
    async fn a_session_that_journals_nothing_settles_without_reading_its_messages() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let denied = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        )
        .with_memory_write_denied(true);
        for identity in [None, Some(denied)] {
            let mut wiring = create_memory_wiring(MemoryWiringOptions {
                runtime: Default::default(),
                skills_usage: Default::default(),
            });
            if let Some(identity) = identity {
                wiring.runtime.contexts.insert("session".into(), identity);
            }
            let mut api = new_test_api();
            register_settled_handler(
                &mut api,
                std::sync::Arc::new(tokio::sync::Mutex::new(wiring)),
                std::sync::Arc::new(new_test_api()),
                std::sync::Arc::new(|| 0.0),
                std::sync::Arc::new(|message: &str| panic!("{message}")),
            );
            let mut context = crate::commands::test_support::extension_context(Default::default());
            context.session_manager = std::sync::Arc::new(UnreadBranch);
            let handler =
                api.registered.handlers[&maho_ext_api::EventKind::AgentSettled][0].clone();
            // The observer still learns the phase of a settle whose branch has entries.
            let controller = maho_ai::utils::abort::AbortController::new();
            let observer = maho_ext_api::SettleObserver::new(controller.signal(), "onSettled");
            maho_ext_api::with_settle_observer(observer.clone(), async {
                handler(
                    &mut maho_ext_api::ExtensionEvent::AgentSettled {
                        fallback_exhausted: None,
                    },
                    &context,
                )
                .await
            })
            .await
            .unwrap();
            assert_eq!(observer.hook_label(), "onSettled.journal.reconcileSession");
            assert!(!paths.transcripts.join("session").exists());
        }
    }
    #[tokio::test]
    async fn a_session_bound_between_the_two_locks_of_a_settle_has_the_settled_turn_journaled() {
        // Given: a session whose restart dropped its binding, and a bind that read the branch before
        // the reply arrived.
        let mut session = bind_with_reconcile(|| async {}).await;
        let entries = settle_entries();
        session.context.session_manager = std::sync::Arc::new(BranchSession(
            entries
                .iter()
                .map(|data| maho_ext_api::SessionEntry {
                    id: data["id"].as_str().unwrap().into(),
                    parent_id: None,
                    timestamp: "2026-01-01T00:00:00.000Z".into(),
                    kind: "message".into(),
                    data: data.clone(),
                })
                .collect(),
        ));
        let mut held = session.wiring.lock().await;
        let identity = held.runtime.resolve_context("session").cloned().unwrap();
        held.unbind("session");
        // When: the wiring goes to whoever asked first, so the bind lands between the settle's check
        // and its second lock.
        let mut event = maho_ext_api::ExtensionEvent::AgentSettled {
            fallback_exhausted: None,
        };
        let mut bind_api = new_test_api();
        let bind = async {
            session
                .wiring
                .lock()
                .await
                .after_bind(
                    &mut bind_api,
                    MemoryAfterBindInput {
                        session_id: "session",
                        identity: identity.clone(),
                        conversation: (&entries[..1]).into(),
                        now_ms: 0,
                    },
                    None,
                    None,
                    || async {},
                    Some(disabled_facts(&identity.identity_paths)),
                    |_, error| panic!("{error}"),
                )
                .await
        };
        let (settled, bound, ()) = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            tokio::join!(
                biased;
                (session.handler)(&mut event, &session.context),
                bind,
                async { drop(held) },
            )
        })
        .await
        .expect("the settle and the bind waited on each other");
        settled.unwrap();
        bound.unwrap();
        // Then
        let rows = session
            .wiring
            .lock()
            .await
            .runtime
            .journal_wiring_for(&identity)
            .journal_for("session")
            .read_entries()
            .unwrap();
        let journaled: Vec<&str> = rows.iter().map(|row| row.source_message_id()).collect();
        assert_eq!(journaled, ["user", "assistant"]);
    }
    #[tokio::test]
    async fn settled_handler_under_an_aborted_observer_journals_nothing() {
        let controller = maho_ai::utils::abort::AbortController::new();
        controller.abort(None);
        let observer = maho_ext_api::SettleObserver::new(controller.signal(), "onSettled");
        let (_root, transcripts, result) = settle_under_observer(observer.clone()).await;
        assert!(result.is_err());
        assert!(!transcripts.exists());
        assert_eq!(observer.hook_label(), "onSettled");
    }

    fn new_test_api() -> maho_ext_api::ExtensionApi {
        maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        )
    }
    fn disabled_facts(
        paths: &memory_core::identity::layout::MemoryIdentityPaths,
    ) -> crate::facts_wiring::MemoryFactsWiringOptions {
        crate::facts_wiring::MemoryFactsWiringOptions {
            identity: "agent".into(),
            identity_paths: paths.clone(),
            facts_enabled: Box::new(|| false),
            debounce_settles: Box::new(|| 4),
            extractor: None,
            now: None,
            warn: std::sync::Arc::new(|message| panic!("{message}")),
        }
    }
    /// A bound session whose turns settle through the registered `agent_settled` handler.
    struct ParkedReconcile {
        _root: tempfile::TempDir,
        wiring: std::sync::Arc<tokio::sync::Mutex<MemoryWiring>>,
        handler: maho_ext_api::ExtensionHandler,
        context: maho_ext_api::ExtensionContext,
    }
    /// Binds "session" with `reconcile` as its recovery pass and registers the settled handler.
    async fn bind_with_reconcile<F: std::future::Future<Output = ()> + Send + 'static>(
        reconcile: impl FnOnce() -> F,
    ) -> ParkedReconcile {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let wiring = std::sync::Arc::new(tokio::sync::Mutex::new(create_memory_wiring(
            MemoryWiringOptions {
                runtime: Default::default(),
                skills_usage: Default::default(),
            },
        )));
        let mut bind_api = new_test_api();
        // The bind returns while the pass it started is still parked.
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            wiring.lock().await.after_bind(
                &mut bind_api,
                MemoryAfterBindInput {
                    session_id: "session",
                    identity,
                    conversation: BranchConversation::default(),
                    now_ms: 0,
                },
                None,
                None,
                reconcile,
                Some(disabled_facts(&paths)),
                |_, error| panic!("{error}"),
            ),
        )
        .await
        .expect("the bind waited on its recovery pass")
        .unwrap();
        let mut api = new_test_api();
        register_settled_handler(
            &mut api,
            wiring.clone(),
            std::sync::Arc::new(new_test_api()),
            std::sync::Arc::new(|| 0.0),
            std::sync::Arc::new(|message: &str| panic!("{message}")),
        );
        let handler = api.registered.handlers[&maho_ext_api::EventKind::AgentSettled][0].clone();
        let mut context = crate::commands::test_support::extension_context(Default::default());
        context.session_manager = std::sync::Arc::new(BranchSession(vec![]));
        ParkedReconcile {
            _root: root,
            wiring,
            handler,
            context,
        }
    }
    impl ParkedReconcile {
        async fn accept_input(&self, input: &str) {
            let activity = self.wiring.lock().await.user_activity.clone();
            activity.record_input(input, "session");
            activity.disposition(input, "started");
        }
        /// One turn end; the watchdog only bounds a failure, it never supplies the completion under test.
        async fn settle(&self, turn: &str) {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(4),
                (self.handler)(
                    &mut maho_ext_api::ExtensionEvent::AgentSettled {
                        fallback_exhausted: None,
                    },
                    &self.context,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("the {turn} settle waited on the recovery pass"));
        }
    }
    #[tokio::test]
    async fn given_a_never_resolving_reflection_reconcile_when_two_turns_settle_then_neither_waits_on_it_cancels_it_or_starts_another_pass()
     {
        // given: a recovery pass that parks until this test releases it.
        let passes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (finished_tx, mut finished) = tokio::sync::oneshot::channel::<()>();
        let counted = passes.clone();
        let bound = bind_with_reconcile(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let _ = entered_tx.send(());
                let _ = released.await;
                let _ = finished_tx.send(());
            }
        })
        .await;
        bound.accept_input("accepted").await;
        // when: the watchdogs bound the assertions, never supply the completion under test.
        tokio::time::timeout(std::time::Duration::from_secs(4), entered)
            .await
            .expect("memory reconciliation entered")
            .unwrap();
        bound.settle("first").await;
        bound.accept_input("accepted-2").await;
        bound.settle("second").await;
        // then: no turn end waited on the pass, the pass outlived both settles, and it was started once.
        assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let wiring = bound.wiring.lock().await;
            let pass = wiring.session_reconciles.get("session").unwrap();
            assert!(!pass.is_finished(), "a settle must not end the pass");
            assert!(!wiring.user_activity.has_reconciled("session"));
        }
        // when: the session shuts down after the pass is released
        release.send(()).unwrap();
        let warnings = std::sync::Mutex::new(Vec::<String>::new());
        bound
            .wiring
            .lock()
            .await
            .on_session_shutdown(
                crate::shutdown_drain::ShutdownReason::Reload,
                "session",
                60_000.0,
                &|| 0.0,
                &mut |step, _| warnings.lock().unwrap().push(step.to_owned()),
                None,
            )
            .await;
        // then: the drain let the retired pass finish within its budget.
        assert!(finished.try_recv().is_ok());
        assert!(
            !warnings
                .lock()
                .unwrap()
                .iter()
                .any(|step| step == "reconcile-settle")
        );
        assert!(bound.wiring.lock().await.session_reconciles.is_empty());
    }
    #[tokio::test]
    async fn given_a_memory_home_that_is_not_a_directory_when_first_user_settle_reconcile_rejects_then_it_is_logged_instead_of_crashing_the_host()
     {
        // given: a recovery pass that fails; the pass runs after the bind returns (#12355), so its
        // failure log is the signal to await.
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (logged_tx, logged) = tokio::sync::oneshot::channel::<()>();
        let logged_tx = std::sync::Mutex::new(Some(logged_tx));
        let captured = logs.clone();
        let warn: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
            std::sync::Arc::new(move |message: &str| {
                captured.lock().unwrap().push(message.to_owned());
                if message.starts_with("memory bind-time reconcile failed")
                    && let Some(sender) = logged_tx.lock().unwrap().take()
                {
                    let _ = sender.send(());
                }
            });
        let bound = bind_with_reconcile(move || async move {
            run_session_reconcile(
                async { Err::<(), String>("memory home is not a directory".into()) },
                warn.as_ref(),
            )
            .await
        })
        .await;
        // when
        bound.accept_input("reconcile-input").await;
        bound.settle("first").await;
        tokio::time::timeout(std::time::Duration::from_secs(5), logged)
            .await
            .expect("the detached reconcile failure log")
            .unwrap();
        // then
        let failures = logs
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.starts_with("memory bind-time reconcile failed"))
            .count();
        assert_eq!(failures, 1);
    }
    // Not ported: wiring-pressure-dream.test.ts "#given system memory above pressure #when the reflection
    // reconcile stalls ..." — the fork has no pressure dream admission (no `pressureDreamAdmission`).

    #[test]
    fn test_unbind_clears_facts_provenance_entry() {
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let identity = crate::context::MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::create_memory_binding("agent", "repo", 0.0),
        );
        let mut wiring = create_memory_wiring(MemoryWiringOptions {
            runtime: Default::default(),
            skills_usage: Default::default(),
        });
        wiring
            .runtime
            .contexts
            .insert("session".into(), identity.clone());
        wiring.runtime.facts_wiring_for(&identity, || {
            crate::facts_wiring::MemoryFactsWiringOptions {
                identity: "agent".into(),
                identity_paths: paths.clone(),
                facts_enabled: Box::new(|| true),
                debounce_settles: Box::new(|| 4),
                extractor: None,
                now: Some(std::sync::Arc::new(|| 0)),
                warn: std::sync::Arc::new(|error| panic!("{error}")),
            }
        });
        let prov = maho_ext_api::ForkProvenance {
            parent_session: "parent".into(),
            inherited_through_entry_id: Some("entry-1".into()),
        };
        wiring
            .runtime
            .existing_facts_wiring("agent")
            .unwrap()
            .set_provenance("session", Some(prov.clone()));
        wiring.record_provenance("session", prov);
        assert!(wiring.provenance_by_session.contains_key("session"));
        assert!(
            wiring
                .runtime
                .existing_facts_wiring("agent")
                .unwrap()
                .provenance("session")
                .is_some()
        );

        wiring.unbind("session");

        assert!(!wiring.provenance_by_session.contains_key("session"));
        assert!(
            wiring
                .runtime
                .existing_facts_wiring("agent")
                .unwrap()
                .provenance("session")
                .is_none()
        );
        assert!(wiring.runtime.resolve_context("session").is_none());
    }

    #[tokio::test]
    async fn input_and_disposition_do_not_wait_on_wiring_lock() {
        let root = tempfile::tempdir().unwrap();
        let component = crate::index::MemoryComponent::new(crate::index::MemoryComponentOptions {
            cwd: root.path().to_path_buf(),
            env: Default::default(),
            load_config: std::sync::Arc::new(|| Ok(serde_json::json!({"memory":{"enabled":true}}))),
            now: std::sync::Arc::new(|| 0.0),
            disabled: std::sync::Arc::new(|| false),
            sync_runner: None,
        });
        let wiring = std::sync::Arc::new(tokio::sync::Mutex::new(create_memory_wiring(
            MemoryWiringOptions {
                runtime: Default::default(),
                skills_usage: Default::default(),
            },
        )));
        let mut api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("memory", Default::default(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let registered = MemoryWiring::register_native(
            wiring.clone(),
            &component,
            &mut api,
            crate::wiring_types::NativeMemoryWiringOptions {
                facts: std::sync::Arc::new(|_, _| Err("unused".into())),
                reconcile: std::sync::Arc::new(|_| Box::pin(async { Ok(()) })),
                initial_status: std::sync::Arc::new(|_, _| {}),
                now: std::sync::Arc::new(|| 0.0),
                warn: std::sync::Arc::new(|_| {}),
            },
            |_| {},
        )
        .unwrap();
        assert!(registered);
        let context = crate::commands::test_support::extension_context(Default::default());
        let session_id = context.session_manager.session_id().to_owned();
        let input_handler = api.registered.handlers[&maho_ext_api::EventKind::Input][0].clone();
        let disp_handler =
            api.registered.handlers[&maho_ext_api::EventKind::InputDisposition][0].clone();

        // Hold the wiring mutex (as shutdown drain or AgentSettled does) across input delivery.
        let held = wiring.lock().await;
        let mut input_event = maho_ext_api::ExtensionEvent::Input(maho_ext_api::InputEvent {
            input_id: "in-1".into(),
            text: "hello".into(),
            images: None,
            source: maho_ext_api::InputSource::Interactive,
            streaming_behavior: None,
        });
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            input_handler(&mut input_event, &context),
        )
        .await
        .expect("input handler must not block on wiring lock")
        .unwrap();
        let mut disp_event = maho_ext_api::ExtensionEvent::InputDisposition {
            input_id: "in-1".into(),
            disposition: maho_ext_api::InputDisposition::Started,
        };
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            disp_handler(&mut disp_event, &context),
        )
        .await
        .expect("input disposition handler must not block on wiring lock")
        .unwrap();
        assert!(held.user_activity.has(&session_id));
    }
}
