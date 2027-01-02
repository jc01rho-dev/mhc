use crate::session_registry::{
    RpcSessionLaunchProfile, RpcSessionRegistryError, SessionCloseState, SessionIdentity,
};
use crate::session_worker_client::{
    SessionWorkerCallbacks, SessionWorkerClient, SpawnSessionWorker,
};
use crate::{
    session_path_reservations::{LiveWorkerPaths, SessionPathReservations, SessionWriteGrant},
    session_registry::RpcSessionState,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
/// The routes one worker's output and lifecycle take back into the host (senpi reaches them
/// through the bound \`SessionEventWriter\` and the router's \`close\`).
pub struct WorkerRoutes {
    pub output: Box<dyn Fn(serde_json::Value, Option<String>) + Send + Sync>,
    pub request_close: Box<dyn Fn() + Send + Sync>,
    /// A worker failure the bound clients see as \`session_error\` (senpi \`fail\`).
    pub failure: Box<dyn Fn(&str) + Send + Sync>,
    /// The worker died with a failure: the terminal close record (senpi \`publishTerminalFailure\`).
    pub terminal_failure: Box<dyn Fn(&str) + Send + Sync>,
    /// The writer's security bridge: which connections can present a grant, and where a settled dialog is recorded
    /// (senpi \`SessionEventWriter\`'s grant methods). \`None\` forwards a worker's grant traffic unchanged.
    pub security: Option<std::sync::Arc<dyn crate::session_worker_client::WorkerSecurityWriter>>,
    /// The host writer's presenter state when private MCP forms are enforced (senpi `writer.mcpPresenters`).
    pub presenters: Option<std::sync::Arc<crate::session_event_writer::SessionMcpPresenters>>,
}
pub struct WorkerSessionEntry {
    pub close: SessionCloseState,
    pub profile: RpcSessionLaunchProfile,
    pub identity: SessionIdentity,
    pub worker: Arc<SessionWorkerClient>,
    pub durable_session_id: Option<String>,
    pub session_path: Option<String>,
    pub cwd: String,
    pub last_command_at: f64,
    pub requested_path_key: Option<String>,
    /// Patches `set_session_context` applied over the frozen open-time context (senpi `contextOverlay`).
    pub context_overlay: Option<crate::session_context_patch::SessionContextOverlay>,
    /// The opener's telemetry answer (senpi#7446 `profile.telemetryConsent`).
    pub telemetry_consent: Option<maho_core::telemetry_consent::TelemetryConsent>,
    failure: Option<String>,
}
#[derive(Default)]
struct RegistryState {
    entries: std::collections::BTreeMap<String, WorkerSessionEntry>,
    /// senpi `onSizeChange` (the in-process registry's hook, kept by the worker registry too).
    on_size_change: Option<crate::session_registry::SizeChangeHook>,
    ownership: WorkerOwnership,
    serial: u64,
}
pub enum WorkerOpen {
    Created(String),
    Attached(String),
}
/// Transport-side lifecycle owner for worker-runtime sessions (senpi \`WorkerSessionRegistry\`):
/// every session runs in its own worker process, and this registry owns admission, attachments
/// and the session-path reservations the workers ask for before they write.
pub struct WorkerSessionRegistry {
    state: Arc<Mutex<RegistryState>>,
    configuration: serde_json::Value,
    spawn: SpawnSessionWorker,
    pub close_grace_ms: u64,
}
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// senpi \`assertValidSessionId\` as a check (the native assertion panics).
fn valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}
fn assert_durable_id_available_in(
    entries: &std::collections::BTreeMap<String, WorkerSessionEntry>,
    id: &str,
    opening_handle: Option<&str>,
) -> Result<(), crate::session_registry::RpcSessionRegistryError> {
    for (handle, entry) in entries {
        if opening_handle == Some(handle.as_str()) {
            continue;
        }
        if entry.close.state == crate::session_registry::RpcSessionState::Closed {
            continue;
        }
        if entry.durable_session_id.as_deref() == Some(id) {
            return Err(crate::session_registry::RpcSessionRegistryError::new(
                "session_id_in_use",
                None,
                None,
            ));
        }
    }
    Ok(())
}

fn set_state(
    state: &mut RegistryState,
    handle: &str,
    next: crate::session_registry::RpcSessionState,
) {
    if let Some(entry) = state.entries.get_mut(handle) {
        entry.close.state = next;
    }
    state.ownership.states.insert(handle.to_owned(), next);
}
impl RegistryState {
    fn reserve(&mut self, handle: &str, path: &str) -> SessionWriteGrant {
        let live = self
            .entries
            .get(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Open)
            .and_then(|entry| entry.worker.snapshot());
        let live = live.as_ref().map(|snapshot| {
            (
                snapshot.live_session_paths.clone(),
                snapshot.session_path.clone(),
            )
        });
        let view = live.as_ref().map(|(paths, session_path)| LiveWorkerPaths {
            live_paths: paths,
            session_path: session_path.as_deref(),
        });
        self.ownership.reserve(handle, path, view.as_ref())
    }
    /// Only compare spellings already tied to a granted identity; caller paths are never inspected here.
    fn known_reservation_key(&self, path: &str) -> Option<String> {
        if self.ownership.reservations.owner(path).is_some() {
            return Some(path.to_owned());
        }
        for entry in self.entries.values() {
            if entry.profile.session_path.as_deref() == Some(path)
                && let Some(key) = &entry.requested_path_key
                && self.ownership.reservations.owner(key).is_some()
            {
                return Some(key.clone());
            }
            if let Some(snapshot) = entry.worker.snapshot()
                && snapshot.state["sessionFile"].as_str() == Some(path)
            {
                return snapshot.session_path;
            }
        }
        None
    }
    fn attach(
        &mut self,
        owner: &str,
        path: &str,
        persona: Option<&crate::session_persona::SessionPersona>,
        retain: bool,
        now: f64,
    ) -> Result<WorkerOpen, RpcSessionRegistryError> {
        // A different persona is refused with its reason first, whatever state the worker is in (senpi#7570).
        if self.entries.get(owner).is_some_and(|entry| {
            crate::session_persona::attach_persona_mismatch(persona, entry.profile.persona.as_ref())
        }) {
            return Err(RpcSessionRegistryError::new(
                "session_path_in_use",
                Some("the session runs under another persona"),
                Some(crate::session_persona::persona_mismatch_detail()),
            ));
        }
        let entry = self
            .entries
            .get_mut(owner)
            .filter(|entry| {
                entry.close.state == RpcSessionState::Open
                    && entry.worker.binding_ready()
                    && entry
                        .worker
                        .snapshot()
                        .and_then(|snapshot| snapshot.session_path)
                        .as_deref()
                        == Some(path)
            })
            .ok_or_else(|| RpcSessionRegistryError::new("session_path_in_use", None, None))?;
        entry.close.attachments += 1;
        // Retention is a property of the live session: any attach may ask for it, none may revoke it.
        entry.close.retain_on_disconnect |= retain;
        entry.last_command_at = now;
        Ok(WorkerOpen::Attached(owner.to_owned()))
    }
}
impl WorkerSessionRegistry {
    pub fn new(
        configuration: serde_json::Value,
        spawn: SpawnSessionWorker,
        close_grace_ms: u64,
    ) -> Self {
        Self {
            state: Default::default(),
            configuration,
            spawn,
            close_grace_ms,
        }
    }
    pub fn size(&self) -> usize {
        lock(&self.state).entries.len()
    }
    /// The live worker processes of this host (senpi `holderPids`). Upstream workers are threads of the
    /// host process; here each is a child process that holds its session's lease, so a held-session
    /// check must count these pids as this host's own family.
    pub fn holder_pids(&self) -> Vec<u32> {
        lock(&self.state)
            .entries
            .values()
            .filter_map(|entry| entry.worker.pid())
            .collect()
    }
    /// senpi `onSizeChange`: told the entry count after every open admits and every worker exit removes one.
    pub fn set_on_size_change(&self, hook: crate::session_registry::SizeChangeHook) {
        lock(&self.state).on_size_change = Some(hook);
    }
    /// Memory admission is the in-process registry's concern: a worker session runs in its own
    /// process and this registry already bounds occupancy with \`too_many_sessions\`.
    pub fn set_worker_admission(&self, _refusal: Option<(u64, u64)>) {}
    pub fn reservation_count(&self, handle: &str) -> usize {
        lock(&self.state).ownership.reservations.count(handle)
    }
    /// Test-only entry insertion (review MEDIUM 2): a worker entry whose profile was built without a persona.
    #[cfg(test)]
    pub fn insert_worker_entry_for_test(
        &self,
        handle: &str,
        profile: &RpcSessionLaunchProfile,
        persona: bool,
    ) {
        let (worker, _outbox) =
            crate::session_worker_client::SessionWorkerClient::detached_for_test();
        let mut profile = profile.clone();
        if !persona {
            profile.persona = None;
        }
        lock(&self.state).entries.insert(
            handle.to_owned(),
            WorkerSessionEntry {
                close: SessionCloseState {
                    state: RpcSessionState::Open,
                    attachments: 1,
                    retain_on_disconnect: false,
                    reservation_key: profile.session_path.clone(),
                    writing: false,
                    close_cause: None,
                },
                identity: crate::session_registry::session_identity(&profile),
                profile,
                worker: std::sync::Arc::new(worker),
                durable_session_id: None,
                session_path: None,
                cwd: String::new(),
                last_command_at: 0.,
                requested_path_key: None,
                context_overlay: None,
                telemetry_consent: None,
                failure: None,
            },
        );
    }
    /// senpi#7979 `adoptRuntimePersona`, worker side: the persona the session's file records, recovered by the host
    /// at admit, is the profile the entry carries, so the attach check and the host-side `bash` refusal see the
    /// persona the worker session actually runs under even when the open named none of it. The file and folder are
    /// the ones the open settled on (`entry.session_path`, `entry.cwd`: a durable-id reopen names no path and a moved
    /// folder is reopened from its own), falling back to the requested profile's only before the open recorded them.
    pub fn adopt_recorded_persona(&self, handle: &str, profile: &RpcSessionLaunchProfile) {
        let (session_path, cwd) = {
            let state = lock(&self.state);
            let Some(entry) = state.entries.get(handle) else {
                return;
            };
            if entry.profile.persona.is_some() {
                return;
            }
            let Some(session_path) = entry
                .session_path
                .clone()
                .or_else(|| profile.session_path.clone())
            else {
                return;
            };
            let cwd = if entry.cwd.is_empty() {
                profile.runtime.cwd.clone()
            } else {
                entry.cwd.clone()
            };
            (session_path, cwd)
        };
        let Some(Ok((persona, recorded_cwd))) =
            crate::session_persona::recorded_session_persona_entries(&session_path)
        else {
            return;
        };
        if !crate::session_persona::same_folder(&cwd, &recorded_cwd) {
            return;
        }
        if let Some(entry) = lock(&self.state).entries.get_mut(handle)
            && entry.profile.persona.is_none()
        {
            entry.profile.persona = Some(persona);
        }
    }
    pub fn with_entry<R>(
        &self,
        handle: &str,
        read: impl FnOnce(&mut WorkerSessionEntry) -> R,
    ) -> Option<R> {
        lock(&self.state).entries.get_mut(handle).map(read)
    }
    pub fn worker(&self, handle: &str) -> Option<Arc<SessionWorkerClient>> {
        lock(&self.state)
            .entries
            .get(handle)
            .map(|entry| Arc::clone(&entry.worker))
    }
    /// senpi \`getForCommand\`: closing sessions accept only the control commands.
    pub fn get_for_command(
        &self,
        handle: &str,
        command: &str,
        now: f64,
    ) -> Result<Arc<SessionWorkerClient>, RpcSessionRegistryError> {
        let mut state = lock(&self.state);
        let entry = state
            .entries
            .get_mut(handle)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        if entry.close.state == RpcSessionState::Quarantined
            || (entry.close.state == RpcSessionState::Closing
                && !matches!(
                    command,
                    "abort" | "abort_bash" | "extension_ui_response" | "extension_ui_progress"
                ))
        {
            return Err(RpcSessionRegistryError::new("session_closing", None, None));
        }
        if !matches!(
            entry.close.state,
            RpcSessionState::Open | RpcSessionState::Closing
        ) {
            return Err(RpcSessionRegistryError::new("unknown_session", None, None));
        }
        // Polling a session nobody holds is observation, not work that needs its runtime; an attached
        // client's polling keeps its session alive exactly as before.
        if entry.close.attachments > 0
            || crate::session_command_activity::refreshes_session_activity(command)
        {
            entry.last_command_at = now;
        }
        Ok(Arc::clone(&entry.worker))
    }
    /// senpi `attachSession` (`attachLiveSession`): a synchronous refcount change on an open entry; never opens a
    /// path and never applies a launch profile. `true` when the attach ended a retained session's parked window.
    pub fn attach_session(&self, handle: &str, now: f64) -> Result<bool, RpcSessionRegistryError> {
        let mut state = lock(&self.state);
        let entry = state
            .entries
            .get_mut(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Open)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        let was_parked = entry.close.retain_on_disconnect && entry.close.attachments == 0;
        entry.close.attachments += 1;
        entry.last_command_at = now;
        Ok(was_parked)
    }
    /// senpi `attach` (the profile half): an attach that names another surface or browser engine moves the live
    /// session to it, and a named permission preset is sent even when the record already names it (senpi#2842).
    ///
    /// NATIVE-DIVERGENCE(senpi awaits the setters before `attachments++`): the native attach takes the attachment
    /// under the registry lock and applies the profile after it, since the worker requests await.
    pub async fn apply_attach_profile(
        &self,
        handle: &str,
        requested: &RpcSessionLaunchProfile,
    ) -> Result<(), String> {
        let (worker, surface, engine, preset) = {
            let mut state = lock(&self.state);
            let Some(entry) = state.entries.get_mut(handle) else {
                return Ok(());
            };
            // Same rule as RpcSessionRegistry and the preset below: an attach that names a surface or engine sends it
            // even when the record already names it, since only the worker sees its live session (senpi#2852).
            let surface = requested.prompt_surface.clone();
            let engine = requested.browser_engine.clone();
            let preset = requested.runtime.permission_preset.clone();
            if let Some(surface) = &surface {
                entry.profile.prompt_surface = Some(surface.clone());
            }
            if let Some(engine) = &engine {
                entry.profile.browser_engine = Some(engine.clone());
            }
            if let Some(preset) = &preset {
                entry.profile.runtime.permission_preset = Some(preset.clone());
            }
            (Arc::clone(&entry.worker), surface, engine, preset)
        };
        if let Some(surface) = surface {
            worker.set_prompt_surface(&surface).await?;
        }
        if let Some(engine) = engine {
            worker.set_browser_engine(&engine).await?;
        }
        if let Some(preset) = preset {
            worker.set_permission_preset(&preset).await?;
        }
        Ok(())
    }
    /// senpi `assertDurableIdAvailable` for the worker's own entries.
    pub fn assert_durable_id_available(
        &self,
        id: &str,
        opening_handle: Option<&str>,
    ) -> Result<(), crate::session_registry::RpcSessionRegistryError> {
        let state = lock(&self.state);
        assert_durable_id_available_in(&state.entries, id, opening_handle)
    }

    pub async fn open_session(
        &self,
        profile: RpcSessionLaunchProfile,
        retain: bool,
        now: f64,
        attach_only: bool,
        admitted_session_id: Option<String>,
        routes: impl FnOnce(&str) -> WorkerRoutes,
    ) -> Result<WorkerOpen, RpcSessionRegistryError> {
        crate::session_registry::validate_profile_paths(&profile)?;
        let (handle, worker) = {
            let mut state = lock(&self.state);
            // Both checks run before the first await, so a concurrent open naming the same durable id
            // finds this one recorded; re-opening the SAME path is an attach, not a collision. The
            // profile id wins over the admitted header, as the in-process registry decides.
            let opening_durable_id = profile
                .durable_session_id
                .clone()
                .or_else(|| admitted_session_id.clone());
            if let Some(id) = &opening_durable_id {
                if let Some(requested_id) = &profile.durable_session_id
                    && !valid_session_id(requested_id)
                {
                    return Err(RpcSessionRegistryError::new(
                        "invalid_session_id",
                        None,
                        None,
                    ));
                }
                let requested = profile
                    .session_path
                    .as_deref()
                    .and_then(|path| state.known_reservation_key(path));
                let identities = state
                    .entries
                    .values()
                    .map(|entry| crate::session_registry::DurableSessionIdentity {
                        state: entry.close.state,
                        durable_session_id: entry.durable_session_id.clone(),
                        reservation_key: entry.close.reservation_key.clone(),
                    })
                    .collect::<Vec<_>>();
                crate::session_registry::check_durable_session_collision(
                    Some(id),
                    requested.as_deref(),
                    &identities,
                )?;
            }
            let known_key = profile
                .session_path
                .as_deref()
                .and_then(|path| state.known_reservation_key(path));
            for entry in state.entries.values() {
                if entry.close.state != RpcSessionState::Quarantined {
                    continue;
                }
                let same_path = profile.session_path.as_deref().is_some_and(|path| {
                    entry.session_path.as_deref() == Some(path)
                        || (known_key.is_some() && entry.close.reservation_key == known_key)
                });
                let same_id = profile
                    .durable_session_id
                    .as_deref()
                    .is_some_and(|id| entry.durable_session_id.as_deref() == Some(id));
                if !same_path && !same_id {
                    continue;
                }
                return Err(RpcSessionRegistryError::new(
                    "session_path_in_use",
                    None,
                    Some(serde_json::json!({
                        "reason": "session_quarantined",
                        "action": "retry",
                        "retry_after_ms": crate::host_reservations::SESSION_PATH_RETRY_AFTER_MS,
                    })),
                ));
            }
            if let Some(key) = known_key
                && let Some(owner) = state.ownership.reservations.owner(&key).map(str::to_owned)
            {
                return state.attach(&owner, &key, profile.persona.as_ref(), retain, now);
            }
            if attach_only {
                return Err(RpcSessionRegistryError::new(
                    crate::rpc_types::RPC_ERROR_SESSION_NOT_HELD,
                    None,
                    Some(
                        serde_json::json!({"reason": "session_not_held", "action": "rediscover_holder"}),
                    ),
                ));
            }
            if state.entries.len() >= crate::session_worker_protocol::SESSION_WORKER_LIMITS.workers
            {
                return Err(RpcSessionRegistryError::new(
                    "too_many_sessions",
                    None,
                    None,
                ));
            }
            state.serial += 1;
            let handle = format!("rpc-{}", state.serial);
            let routes = routes(&handle);
            let worker = Arc::new(
                SessionWorkerClient::spawn(&self.spawn, self.callbacks(&handle, routes)).map_err(
                    |error| {
                        RpcSessionRegistryError::new("open_failed", Some(&error.to_string()), None)
                    },
                )?,
            );
            let stored = crate::session_registry::frozen_profile(&profile);
            state.entries.insert(
                handle.clone(),
                WorkerSessionEntry {
                    close: SessionCloseState {
                        state: RpcSessionState::Opening,
                        attachments: 1,
                        retain_on_disconnect: retain,
                        reservation_key: None,
                        writing: true,
                        close_cause: None,
                    },
                    identity: crate::session_registry::session_identity(&stored),
                    cwd: profile.runtime.cwd.clone(),
                    durable_session_id: opening_durable_id.clone(),
                    session_path: None,
                    profile: stored,
                    worker: Arc::clone(&worker),
                    last_command_at: now,
                    requested_path_key: None,
                    context_overlay: None,
                    telemetry_consent: profile.telemetry_consent,
                    failure: None,
                },
            );
            state
                .ownership
                .states
                .insert(handle.clone(), RpcSessionState::Opening);
            if let Some(hook) = &state.on_size_change {
                hook(state.entries.len());
            }
            (handle, worker)
        };
        match self
            .commit_open(
                &handle,
                &worker,
                &profile,
                retain,
                now,
                admitted_session_id.clone(),
            )
            .await
        {
            Ok(open) => Ok(open),
            Err(error) => {
                set_state(
                    &mut lock(&self.state),
                    &handle,
                    RpcSessionState::Quarantined,
                );
                worker.quarantine();
                // A worker that dies before commit (for example one that cannot load its modules) closes what the
                // open is still waiting on: name why the worker died instead, as the commit check above does
                // (#4037, #1953).
                Err(self.named_worker_failure(&handle, error))
            }
        }
    }
    /// A failure that is only the worker's death is re-thrown with the worker's own recorded reason (senpi
    /// `closedByWorkerDeath`); any other failure is answered as it stands.
    fn named_worker_failure(
        &self,
        handle: &str,
        error: RpcSessionRegistryError,
    ) -> RpcSessionRegistryError {
        let failure = lock(&self.state)
            .entries
            .get(handle)
            .and_then(|entry| entry.failure.clone());
        match failure {
            Some(failure) if crate::session_worker_protocol::closed_by_worker_death(&error) => {
                RpcSessionRegistryError::new(
                    "open_failed",
                    Some(failure.trim_start_matches("open_failed: ")),
                    None,
                )
            }
            _ => error,
        }
    }
    async fn commit_open(
        &self,
        handle: &str,
        worker: &SessionWorkerClient,
        profile: &RpcSessionLaunchProfile,
        retain: bool,
        now: f64,
        admitted_session_id: Option<String>,
    ) -> Result<WorkerOpen, RpcSessionRegistryError> {
        let path = worker
            .prepare(&self.configuration, profile)
            .await
            .map_err(|error| self.open_error(handle, &error))?;
        {
            let mut state = lock(&self.state);
            if let Some(owner) = state.ownership.reservations.owner(&path).map(str::to_owned) {
                let attached = state.attach(&owner, &path, profile.persona.as_ref(), retain, now);
                set_state(&mut state, handle, RpcSessionState::Quarantined);
                drop(state);
                worker.quarantine();
                return attached;
            }
            // The worker resolved any alias and did not attach. Check and publish the durable id
            // (profile first, then the admitted header) atomically under the same lock before
            // reserving or committing (senpi#3107), as the in-process registry does.
            let opening_durable_id = profile
                .durable_session_id
                .clone()
                .or_else(|| admitted_session_id.clone());
            if let Some(opening) = &opening_durable_id {
                assert_durable_id_available_in(&state.entries, opening, Some(handle))?;
            }
            let grant = state.reserve(handle, &path);
            if let Some(code) = grant.denial_code() {
                return Err(RpcSessionRegistryError::new(code, None, None));
            }
            if let Some(entry) = state.entries.get_mut(handle) {
                if let Some(opening) = &opening_durable_id {
                    entry.durable_session_id = Some(opening.clone());
                }
                entry.close.reservation_key = Some(path.clone());
                entry.requested_path_key = profile.session_path.as_ref().map(|_| path.clone());
                entry.session_path = Some(path.clone());
            }
        }
        let snapshot = worker
            .commit()
            .await
            .map_err(|error| self.open_error(handle, &error))?;
        let mut state = lock(&self.state);
        let snapshot_id = snapshot.state["sessionId"].as_str().map(str::to_owned);
        if state
            .entries
            .get(handle)
            .is_some_and(|entry| entry.close.state == RpcSessionState::Opening)
            && let Some(id) = snapshot_id.as_deref()
        {
            assert_durable_id_available_in(&state.entries, id, Some(handle))?;
        }
        let entry = state
            .entries
            .get_mut(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Opening);
        let Some(entry) = entry else {
            let failure = state
                .entries
                .get(handle)
                .and_then(|entry| entry.failure.clone());
            return Err(failure.map_or_else(
                || RpcSessionRegistryError::new("session_closing", None, None),
                |failure| RpcSessionRegistryError::new("open_failed", Some(&failure), None),
            ));
        };
        entry.durable_session_id = snapshot_id;
        if let Some(cwd) = snapshot.state["cwd"].as_str() {
            entry.cwd = cwd.to_owned();
        }
        set_state(&mut state, handle, RpcSessionState::Open);
        Ok(WorkerOpen::Created(handle.to_owned()))
    }
    /// The open only learns that its entry left \`opening\`, never why: a worker that died reports its
    /// own reason instead of \`session_closing\`.
    fn open_error(&self, handle: &str, error: &str) -> RpcSessionRegistryError {
        let failure = lock(&self.state)
            .entries
            .get(handle)
            .and_then(|entry| entry.failure.clone());
        RpcSessionRegistryError::new(
            "open_failed",
            Some(failure.as_deref().unwrap_or(error)),
            None,
        )
    }
    fn callbacks(&self, handle: &str, routes: WorkerRoutes) -> SessionWorkerCallbacks {
        let weak: Weak<Mutex<RegistryState>> = Arc::downgrade(&self.state);
        let routes = Arc::new(routes);
        let (reserve, reconcile, failure, exit) = (weak.clone(), weak.clone(), weak.clone(), weak);
        let (reserve_handle, reconcile_handle, failure_handle, exit_handle) = (
            handle.to_owned(),
            handle.to_owned(),
            handle.to_owned(),
            handle.to_owned(),
        );
        let (output_routes, close_routes, failure_routes, exit_routes) = (
            Arc::clone(&routes),
            Arc::clone(&routes),
            Arc::clone(&routes),
            routes,
        );
        let security = output_routes.security.clone();
        let presenters = output_routes.presenters.clone();
        SessionWorkerCallbacks {
            reserve: Box::new(move |path| {
                reserve
                    .upgrade()
                    .map_or(SessionWriteGrant::Conflict, |state| {
                        lock(&state).reserve(&reserve_handle, path)
                    })
            }),
            // Only a fully open entry reports live writers; anything else keeps every grant until exit.
            reconcile: Box::new(move |live, session_path| {
                let Some(state) = reconcile.upgrade() else {
                    return;
                };
                let mut state = lock(&state);
                state.ownership.reconcile(
                    &reconcile_handle,
                    &LiveWorkerPaths {
                        live_paths: live,
                        session_path,
                    },
                );
                if state.ownership.states.get(&reconcile_handle) == Some(&RpcSessionState::Open)
                    && let Some(path) = session_path
                    && let Some(entry) = state.entries.get_mut(&reconcile_handle)
                {
                    entry.close.reservation_key = Some(path.to_owned());
                    entry.session_path = Some(path.to_owned());
                }
            }),
            output: Box::new(move |record, connection| (output_routes.output)(record, connection)),
            request_close: Box::new(move || (close_routes.request_close)()),
            failure: Box::new(move |error| {
                let closing = if let Some(state) = failure.upgrade() {
                    let mut state = lock(&state);
                    let closing = state
                        .entries
                        .get(&failure_handle)
                        .is_some_and(|entry| entry.close.state == RpcSessionState::Closing);
                    if let Some(entry) = state.entries.get_mut(&failure_handle) {
                        entry.failure = Some(error.to_owned());
                    }
                    if !closing {
                        set_state(&mut state, &failure_handle, RpcSessionState::Quarantined);
                    }
                    closing
                } else {
                    false
                };
                if closing {
                    return;
                }
                eprintln!("senpi rpc session {failure_handle} quarantined: {error}");
                (failure_routes.failure)(error);
            }),
            exit: Box::new(move || {
                let failure = exit.upgrade().and_then(|state| {
                    let mut state = lock(&state);
                    let entry = state.entries.remove(&exit_handle);
                    state.ownership.exited(&exit_handle);
                    if entry.is_some()
                        && let Some(hook) = &state.on_size_change
                    {
                        hook(state.entries.len());
                    }
                    entry.and_then(|entry| {
                        (entry.close.state != RpcSessionState::Closing)
                            .then_some(entry.failure)
                            .flatten()
                    })
                });
                if let Some(error) = failure {
                    (exit_routes.terminal_failure)(&error);
                }
            }),
            security,
            presenters,
        }
    }
    pub fn mark_close(
        &self,
        handle: &str,
        detach: bool,
    ) -> Result<crate::session_teardown::CloseClaim, RpcSessionRegistryError> {
        let mut state = lock(&self.state);
        let entry = state
            .entries
            .get_mut(handle)
            .ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        entry.close.writing =
            crate::session_teardown::session_is_writing(Some(entry.worker.busy()), None);
        let claim = crate::session_teardown::begin_session_close(&mut entry.close, detach)?;
        let next = entry.close.state;
        state.ownership.states.insert(handle.to_owned(), next);
        Ok(claim)
    }
    /// Ends a session regardless of attachments (eviction, handoff, the worker's own close request);
    /// answers the retained path a parked session reopens by, or \`None\` when nothing was open.
    pub fn force_close(&self, handle: &str) -> Option<Option<String>> {
        self.force_close_matching(handle, |_| true)
    }
    /// `force_close` for a sweep decision: only closes the session when it is still the same open,
    /// idle session the sweep saw — `last_command_at` unchanged and not busy.
    pub fn force_close_if_idle(
        &self,
        handle: &str,
        decided_last_command_at: f64,
    ) -> Option<Option<String>> {
        self.force_close_matching(handle, |entry| {
            entry.last_command_at == decided_last_command_at && !entry.worker.busy()
        })
    }
    fn force_close_matching(
        &self,
        handle: &str,
        matches: impl FnOnce(&WorkerSessionEntry) -> bool,
    ) -> Option<Option<String>> {
        let mut state = lock(&self.state);
        let entry = state
            .entries
            .get_mut(handle)
            .filter(|entry| entry.close.state == RpcSessionState::Open && matches(entry))?;
        let parked = if entry.close.retain_on_disconnect {
            entry.session_path.clone()
        } else {
            None
        };
        entry.close.attachments = 0;
        set_state(&mut state, handle, RpcSessionState::Closing);
        Some(parked)
    }
    /// Asks the worker to leave and waits for its actual exit; the grace deadline quarantines it.
    pub async fn close_marked(&self, handle: &str) -> Result<(), RpcSessionRegistryError> {
        let close = {
            let state = lock(&self.state);
            state
                .entries
                .get(handle)
                .filter(|entry| entry.close.state == RpcSessionState::Closing)
                .map(|entry| (Arc::clone(&entry.worker), entry.close.close_cause))
        };
        let (worker, cause) =
            close.ok_or_else(|| RpcSessionRegistryError::new("unknown_session", None, None))?;
        worker.close(self.close_grace_ms, cause).await;
        Ok(())
    }
    pub fn list_sessions(&self, include_workers: bool) -> Vec<serde_json::Value> {
        let now = crate::connection_handler::now_ms();
        lock(&self.state).entries.iter().filter(|(_,entry)|include_workers||entry.identity.kind!=maho_ext_api::SessionKind::Worker).map(|(handle,entry)|{
            let snapshot=entry.worker.snapshot();let state=snapshot.as_ref().map(|snapshot|&snapshot.state);
            let status=match entry.close.state{RpcSessionState::Opening=>"opening",RpcSessionState::Open=>"open",RpcSessionState::Closing|RpcSessionState::Quarantined=>"closing",RpcSessionState::Closed=>"closed"};
            let mut row=serde_json::json!({"sessionId":handle,"cwd":state.and_then(|state|state["cwd"].as_str()).unwrap_or(entry.cwd.as_str()),"status":status,"attachments":entry.close.attachments.max(0),"kind":if entry.identity.kind==maho_ext_api::SessionKind::Worker{"worker"}else{"interactive"},"tool_child":{"state":"none"}});
            row["idleMs"]=(now-entry.last_command_at).max(0.0).into();
            // senpi: a worker isolate's session has no tool child of its own yet (senpi#3566 todo 4 serves the in-process host), so the row stays `none`.
            row["retain_on_disconnect"]=entry.close.retain_on_disconnect.into();
            // senpi#7580: a memory-only session's row says so; it still counts as a live session.
            if entry.profile.memory_only{row["persistence"]="none".into();}
            if let Some(id)=state.and_then(|state|state["sessionId"].as_str()).map(str::to_owned).or_else(||entry.durable_session_id.clone()){row["durableSessionId"]=id.into();}
            if let Some(path)=state.and_then(|state|state["sessionFile"].as_str()).map(str::to_owned).or_else(||entry.session_path.clone()){row["sessionPath"]=path.into();}
            if let Some(name)=state.and_then(|state|state["sessionName"].as_str()){row["name"]=name.into();}
            if state.is_some_and(|state|state["isStreaming"]==true) && let Some(wait)=state.and_then(|state|state.get("retryWait")).and_then(|value|serde_json::from_value::<maho_core::retry_wait::RetryWait>(value.clone()).ok()) && let Ok(redacted)=serde_json::to_value(maho_core::retry_wait::redacted_retry_wait(&wait)){row["waiting"]=redacted;}
            // senpi#7583/#8017: the worker published its row hold with its state snapshot.
            if let Some(hold)=state.and_then(crate::session_row_hold::worker_state_row_hold) && let Ok(value)=serde_json::to_value(&hold){row["hold"]=value;}
            if include_workers{row["context"]=serde_json::Value::Object(crate::session_context_patch::published_session_context(&entry.identity.context,entry.context_overlay.as_ref()));}
            row
        }).collect()
    }
}

#[derive(Default)]
pub struct WorkerOwnership {
    pub states: HashMap<String, RpcSessionState>,
    pub reservations: SessionPathReservations,
}
impl WorkerOwnership {
    pub fn reserve(
        &mut self,
        handle: &str,
        path: &str,
        live: Option<&LiveWorkerPaths<'_>>,
    ) -> SessionWriteGrant {
        let Some(state) = self.states.get(handle) else {
            return SessionWriteGrant::Conflict;
        };
        if self.reservations.owner(path) == Some(handle) {
            return SessionWriteGrant::Granted;
        }
        if !matches!(state, RpcSessionState::Opening | RpcSessionState::Open) {
            return SessionWriteGrant::Conflict;
        }
        self.reservations.reserve(
            handle,
            path,
            if *state == RpcSessionState::Open {
                live
            } else {
                None
            },
        )
    }
    pub fn reconcile(&mut self, handle: &str, live: &LiveWorkerPaths<'_>) {
        if self.states.get(handle) == Some(&RpcSessionState::Open) {
            self.reservations.reconcile(handle, live);
        }
    }
    pub fn exited(&mut self, handle: &str) {
        self.states.remove(handle);
        self.reservations.release_all(handle);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quarantine_retains_existing_writer_claim_until_actual_exit() {
        let mut registry = WorkerOwnership::default();
        registry
            .states
            .insert("one".into(), RpcSessionState::Opening);
        assert_eq!(
            registry.reserve("one", "/path", None),
            SessionWriteGrant::Granted
        );
        registry
            .states
            .insert("one".into(), RpcSessionState::Quarantined);
        registry.reconcile(
            "one",
            &LiveWorkerPaths {
                live_paths: &[],
                session_path: None,
            },
        );
        assert_eq!(
            registry.reserve("one", "/path", None),
            SessionWriteGrant::Granted
        );
        assert_eq!(
            registry.reserve("one", "/other", None),
            SessionWriteGrant::Conflict
        );
        registry.states.insert("two".into(), RpcSessionState::Open);
        assert_eq!(
            registry.reserve("two", "/path", None),
            SessionWriteGrant::Conflict
        );
        registry.exited("one");
        assert_eq!(
            registry.reserve("two", "/path", None),
            SessionWriteGrant::Granted
        );
    }
    fn registry_with_entry(state: RpcSessionState, attachments: i64) -> WorkerSessionRegistry {
        let spawn: SpawnSessionWorker = Arc::new(|| Err(std::io::Error::other("unused")));
        let registry = WorkerSessionRegistry::new(serde_json::json!({}), spawn, 0);
        let (worker, _outbox) = SessionWorkerClient::detached_for_test();
        let profile = RpcSessionLaunchProfile::default();
        lock(&registry.state).entries.insert(
            "rpc-1".into(),
            WorkerSessionEntry {
                close: SessionCloseState {
                    state,
                    attachments,
                    retain_on_disconnect: true,
                    reservation_key: None,
                    writing: false,
                    close_cause: None,
                },
                identity: crate::session_registry::session_identity(&profile),
                profile,
                worker: Arc::new(worker),
                durable_session_id: None,
                session_path: None,
                cwd: String::new(),
                last_command_at: 0.,
                requested_path_key: None,
                context_overlay: None,
                telemetry_consent: None,
                failure: None,
            },
        );
        registry
    }
    /// senpi#7583: a worker row carries the hold its published state reports (the state builder's own `holds`), and
    /// no `hold` key for `holds: null` or holds this host cannot read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_row_reports_the_hold_its_published_state_carries() {
        let session = crate::connection_handler::test_support::session();
        session.hold_automatic_turns();
        let held = crate::connection_handler::build_rpc_session_state(&session, None);
        for (state, reported) in [
            (held, true),
            (serde_json::json!({"sessionId": "w", "holds": null}), false),
            (
                serde_json::json!({"sessionId": "w", "holds": [{"kind": "bogus"}]}),
                false,
            ),
        ] {
            let registry = registry_with_entry(RpcSessionState::Open, 1);
            lock(&registry.state)
                .entries
                .get("rpc-1")
                .expect("entry")
                .worker
                .install_snapshot_for_test(crate::session_worker_protocol::WorkerSnapshot {
                    state,
                    session_path: None,
                    live_session_paths: Vec::new(),
                    busy: false,
                    handoff_busy: None,
                    streaming: false,
                });
            let rows = registry.list_sessions(true);
            let row = &rows[0];
            assert_eq!(row.get("hold").is_some(), reported, "{row}");
            if reported {
                assert_eq!(row["hold"]["kind"], "unattended", "{row}");
                assert_eq!(row["hold"]["key"], "host-drain", "{row}");
                assert_eq!(row["hold"]["queueDepth"], 0, "{row}");
            }
        }
    }
    #[tokio::test]
    async fn an_open_naming_a_quarantined_session_is_refused_with_retry_detail() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_string_lossy().into_owned();
        let session_path = root.path().join("s.jsonl").to_string_lossy().into_owned();
        let registry = registry_with_entry(RpcSessionState::Quarantined, 1);
        {
            let mut state = lock(&registry.state);
            let entry = state.entries.get_mut("rpc-1").unwrap();
            entry.session_path = Some(session_path.clone());
            entry.close.reservation_key = Some(session_path.clone());
            entry.durable_session_id = Some("0199f0d4-6452-7000-8000-000000000001".into());
            state
                .ownership
                .reservations
                .reserve("rpc-1", &session_path, None);
        }
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = cwd;
        profile.session_path = Some(session_path.clone());
        let error = registry
            .open_session(profile.clone(), false, 0., false, None, |_| {
                panic!("a quarantined session refusal must not allocate routes")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "session_path_in_use");
        assert_eq!(
            error.detail,
            Some(serde_json::json!({
                "reason": "session_quarantined",
                "action": "retry",
                "retry_after_ms": crate::host_reservations::SESSION_PATH_RETRY_AFTER_MS,
            }))
        );
        assert_eq!(registry.reservation_count("rpc-1"), 1);
    }

    #[tokio::test]
    async fn attach_only_refuses_before_spawning_or_allocating_an_entry() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = root.path().to_string_lossy().into_owned();
        let spawn: SpawnSessionWorker = Arc::new(|| panic!("attach-only must not spawn"));
        let registry = WorkerSessionRegistry::new(serde_json::json!({}), spawn, 0);
        let error = registry
            .open_session(profile, false, 0., true, None, |_| {
                panic!("attach-only must not allocate routes")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "session_not_held");
        assert_eq!(registry.size(), 0);
        assert_eq!(lock(&registry.state).serial, 0);
    }
    // senpi `getForCommand`: polling a session nobody holds is observation and leaves its idle clock alone.
    #[test]
    fn polling_an_unattached_session_does_not_refresh_its_activity() {
        let registry = registry_with_entry(RpcSessionState::Open, 0);
        registry.get_for_command("rpc-1", "get_state", 5.).unwrap();
        assert_eq!(
            registry.with_entry("rpc-1", |entry| entry.last_command_at),
            Some(0.)
        );
        registry.get_for_command("rpc-1", "prompt", 7.).unwrap();
        assert_eq!(
            registry.with_entry("rpc-1", |entry| entry.last_command_at),
            Some(7.)
        );
        let attached = registry_with_entry(RpcSessionState::Open, 1);
        attached.get_for_command("rpc-1", "get_state", 9.).unwrap();
        assert_eq!(
            attached.with_entry("rpc-1", |entry| entry.last_command_at),
            Some(9.)
        );
    }
    #[test]
    fn worker_listing_clamps_future_activity_to_zero_idle_time() {
        let registry = registry_with_entry(RpcSessionState::Open, 0);
        registry
            .get_for_command("rpc-1", "prompt", f64::MAX)
            .unwrap();
        assert_eq!(registry.list_sessions(false)[0]["idleMs"], 0.0);
    }
    // senpi `attachSession`: only an open entry takes a live attach, and joining a parked one is reported.
    #[test]
    fn attach_session_counts_only_open_entries_and_reports_a_parked_resume() {
        let registry = registry_with_entry(RpcSessionState::Open, 0);
        assert_eq!(registry.attach_session("rpc-1", 3.), Ok(true));
        assert_eq!(registry.attach_session("rpc-1", 4.), Ok(false));
        assert_eq!(
            registry.with_entry("rpc-1", |entry| entry.close.attachments),
            Some(2)
        );
        let closing = registry_with_entry(RpcSessionState::Closing, 1);
        assert_eq!(
            closing.attach_session("rpc-1", 3.).unwrap_err().code,
            "unknown_session"
        );
        assert_eq!(
            registry.attach_session("missing", 3.).unwrap_err().code,
            "unknown_session"
        );
    }
    // senpi `attach`: a worker whose binding is not installed yet cannot be joined.
    #[test]
    fn an_attach_to_a_worker_before_its_binding_is_refused() {
        let registry = registry_with_entry(RpcSessionState::Open, 1);
        assert_eq!(
            lock(&registry.state)
                .attach("rpc-1", "/p", None, false, 1.)
                .err()
                .map(|error| error.code),
            Some("session_path_in_use".to_owned())
        );
    }
    #[test]
    fn opening_cannot_release_claims_from_incomplete_snapshot() {
        let mut registry = WorkerOwnership::default();
        registry
            .states
            .insert("one".into(), RpcSessionState::Opening);
        registry.reserve("one", "/old", None);
        let live = LiveWorkerPaths {
            live_paths: &[],
            session_path: Some("/new"),
        };
        registry.reconcile("one", &live);
        assert_eq!(registry.reservations.count("one"), 1);
        registry.states.insert("one".into(), RpcSessionState::Open);
        registry.reconcile("one", &live);
        assert_eq!(registry.reservations.count("one"), 0);
    }
    #[tokio::test]
    async fn an_open_by_an_admitted_id_colliding_with_a_live_session_is_refused_before_spawning() {
        let root = tempfile::tempdir().unwrap();
        let registry = registry_with_entry(RpcSessionState::Open, 1);
        lock(&registry.state)
            .entries
            .get_mut("rpc-1")
            .expect("rpc-1")
            .durable_session_id = Some("dup-id".into());
        let mut profile = RpcSessionLaunchProfile::default();
        profile.runtime.cwd = root.path().to_string_lossy().into_owned();
        let error = registry
            .open_session(profile, false, 0., false, Some("dup-id".into()), |_| {
                panic!("a colliding admitted id must not allocate routes")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "session_id_in_use");
        assert_eq!(registry.size(), 1);
        assert_eq!(lock(&registry.state).serial, 0);
    }
    #[test]
    fn assert_durable_id_available_rejects_live_collision_and_ignores_self_or_closed() {
        let registry = registry_with_entry(RpcSessionState::Open, 1);
        lock(&registry.state)
            .entries
            .get_mut("rpc-1")
            .expect("rpc-1")
            .durable_session_id = Some("dup-id".into());
        assert_eq!(
            registry
                .assert_durable_id_available("dup-id", Some("rpc-2"))
                .expect_err("live collision refused")
                .code,
            "session_id_in_use"
        );
        assert!(
            registry
                .assert_durable_id_available("dup-id", Some("rpc-1"))
                .is_ok()
        );
        set_state(&mut lock(&registry.state), "rpc-1", RpcSessionState::Closed);
        assert!(
            registry
                .assert_durable_id_available("dup-id", Some("rpc-2"))
                .is_ok()
        );
    }

    // A worker that fails while its session is closing dies as part of that close: it is not quarantined and no client
    // hears a failure. The same failure of an open session is both.
    #[test]
    fn a_worker_failure_is_reported_only_when_its_session_is_not_closing() {
        for (state, after, reported) in [
            (RpcSessionState::Closing, RpcSessionState::Closing, false),
            (RpcSessionState::Open, RpcSessionState::Quarantined, true),
        ] {
            let registry = registry_with_entry(state, 1);
            let heard = Arc::new(Mutex::new(Vec::new()));
            let (failed, ended) = (Arc::clone(&heard), Arc::clone(&heard));
            let callbacks = registry.callbacks(
                "rpc-1",
                WorkerRoutes {
                    output: Box::new(|_, _| {}),
                    request_close: Box::new(|| {}),
                    failure: Box::new(move |error| {
                        lock(&failed).push(format!("failure: {error}"));
                    }),
                    terminal_failure: Box::new(move |error| {
                        lock(&ended).push(format!("terminal: {error}"));
                    }),
                    security: None,
                    presenters: None,
                },
            );
            (callbacks.failure)("boom");
            assert_eq!(lock(&registry.state).entries["rpc-1"].close.state, after);
            (callbacks.exit)();
            assert_eq!(registry.size(), 0);
            let expected: &[&str] = if reported {
                &["failure: boom", "terminal: boom"]
            } else {
                &[]
            };
            assert_eq!(*lock(&heard), expected);
        }
    }
}
