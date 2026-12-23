use crate::context::MemoryIdentityContext;
use memory_core::{
    identity::resolve::{MemoryIdentity, sanitize_to_slug},
    journal::store::{TranscriptJournal, TranscriptJournalOptions},
    reflection::{ReflectionReservationStore, ReflectionReservationStoreOptions},
};
use std::sync::Arc;
#[derive(Default)]
pub struct IdentitySandbox {
    built: Option<crate::sandbox::SandboxTransform>,
    built_broker: Option<std::path::PathBuf>,
    /// A bwrap probe can degrade one spawn and not the next, so the state is reported per spawn,
    /// but only when it changes: degraded spawns log once per distinct warning (a new probe reason
    /// warns again), never once per spawn, and the first usable spawn after them logs the recovery
    /// (omo #12378, #12763).
    reported_warning: Option<String>,
}
pub const SANDBOX_RESTORED_MESSAGE: &str = "memory reflection sandbox restored";
pub use maho_omo_agent_home::resolve_agent_home::AGENT_DIR_ENV_NAMES;
pub struct IdentitySandboxInput<'a> {
    pub identity: &'a MemoryIdentityContext,
    pub policy: crate::sandbox::SandboxPolicy,
    pub agent_dir: &'a std::path::Path,
    pub platform: &'a str,
    pub probe: Option<&'a dyn Fn(&str) -> crate::sandbox_bwrap_probe::SandboxUsability>,
}
impl IdentitySandbox {
    pub fn apply(
        &mut self,
        input: IdentitySandboxInput<'_>,
        mut args: crate::worker::spawn_types::ReflectionSpawnArgs,
        which: &dyn Fn(&str) -> Option<String>,
        warn: impl FnOnce(&str),
    ) -> Result<crate::worker::spawn_types::ReflectionSpawnArgs, String> {
        let IdentitySandboxInput {
            identity,
            policy,
            agent_dir,
            platform,
            probe,
        } = input;
        let broker_dir = args
            .env
            .get("MAHO_FACTS_LOCK_BROKER")
            .and_then(|endpoint| std::path::Path::new(endpoint).parent())
            .map(std::path::Path::to_path_buf);
        if self.built.as_ref().is_none_or(|built| built.probe_degraded)
            || self.built_broker != broker_dir
        {
            let mut writes = vec![
                identity.identity_paths.reflection_sessions.clone(),
                identity.identity_paths.reflection.clone(),
            ];
            writes.extend(crate::sandbox::agent_state_dirs(agent_dir));
            writes.extend(crate::sandbox::omo_state_dirs(agent_dir));
            if let Some(config) = args
                .env
                .get("XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
                .filter(|config| config.is_absolute())
            {
                writes.push(config);
            }
            writes.extend(
                crate::sandbox::agent_cache_dir(&args.env, platform).filter(|cache| cache.exists()),
            );
            let protected = crate::sandbox::protected_agent_paths(agent_dir);
            let broker_dirs = broker_dir.as_slice();
            let transform = crate::sandbox::build_sandbox_transform(
                &crate::sandbox::ReflectionSandboxInput {
                    policy,
                    worktree_dir: &identity.identity_paths.worktrees,
                    git_common_dir: &identity.identity_paths.repo,
                    payload_paths: std::slice::from_ref(&identity.identity_paths.transcripts),
                    runtime_writes: &writes,
                    foreign_roots: &[],
                    command: &args.command,
                    env: &args.env,
                    platform,
                    probe,
                    protected_dirs: &protected,
                    readonly_dirs: broker_dirs,
                },
                which,
            )
            .map_err(|error| error.to_string())?;
            self.built = Some(transform);
            self.built_broker = broker_dir;
        }
        let built = self.built.as_ref().ok_or("Missing identity sandbox")?;
        if built.warning != self.reported_warning {
            match &built.warning {
                Some(warning) => warn(warning),
                None => warn(SANDBOX_RESTORED_MESSAGE),
            }
            self.reported_warning = built.warning.clone();
        }
        let transformed = built.apply(crate::sandbox_contracts::SandboxSpawnArgs {
            command: args.command,
            args: args.args,
            cwd: args.cwd,
            env: args.env,
        });
        args.command = transformed.command;
        args.args = transformed.args;
        args.cwd = transformed.cwd;
        args.env = transformed.env;
        for name in AGENT_DIR_ENV_NAMES {
            args.env
                .insert(name.into(), agent_dir.to_string_lossy().into_owned());
        }
        Ok(args)
    }
}

pub fn as_memory_identity(context: &MemoryIdentityContext) -> MemoryIdentity {
    MemoryIdentity {
        id: context.identity.clone(),
        safe_slug: sanitize_to_slug(&context.identity),
        paths: context.identity_paths.clone(),
    }
}
pub struct MemoryIdentityRuntime {
    pub identity: MemoryIdentityContext,
    pub store: Arc<ReflectionReservationStore>,
    pub runner: crate::worker::runner::SenpiSubprocessRunner,
    pub sandbox: IdentitySandbox,
    /// The one identity-wide reconcile in flight (upstream `reconciliation`).
    reconciliation: std::sync::Mutex<Option<ReconcileFlight>>,
    /// Taken before a pass that then left nothing to reconcile and no reservation held. A reservation
    /// write replaces active.lock or pending.json, and adding or removing a run directory changes runs/,
    /// so an equal stamp means no state a new pass would act on has changed (omo #12355). The reflection
    /// directory's own mtime is not used: the scheduler lock is created and removed there by every pass.
    settled_runs_stamp: std::sync::Mutex<Option<RunsStamp>>,
}
/// Options of one identity-wide reconcile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdentityReconcileOptions {
    /// Returns at once when the last pass left every run directory reconciled and no run directory
    /// was added or removed since.
    pub skip_unchanged: bool,
    /// How a pass that starts the shared flight meets a held reflection-scheduler lock.
    pub on_scheduler_contention: SchedulerContention,
}
/// How one reconcile pass meets a held reflection-scheduler lock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchedulerContention {
    /// Skips what the lock guards, so a pass on a turn's budget never waits on another holder.
    #[default]
    Defer,
    /// Takes the lock's bounded wait instead, for a pass that runs beside the turn and would otherwise
    /// lose to the turn's own short reservation reads (omo #12355). A waiting pass is not deferred, so
    /// it also observes a live run up to its deadline (upstream's default `waitPolicy: "deadline"`).
    Wait,
}
type RunsStamp = Vec<Option<std::time::SystemTime>>;
type ReconcileOutcome = Result<Vec<(String, String)>, String>;
/// The shared flight: its first observer owns cancellation; others wait for its outcome.
struct ReconcileFlight {
    id: u64,
    signal: Option<maho_ext_api::AbortSignal>,
    done: tokio::sync::watch::Receiver<Option<ReconcileOutcome>>,
}
struct ClearFlight<'a> {
    slot: &'a std::sync::Mutex<Option<ReconcileFlight>>,
    id: u64,
}
impl Drop for ClearFlight<'_> {
    fn drop(&mut self) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|flight| flight.id == self.id) {
            *slot = None;
        }
    }
}
static NEXT_FLIGHT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn create_identity_runtime(
    identity: MemoryIdentityContext,
    settings: &serde_json::Value,
) -> Result<MemoryIdentityRuntime, String> {
    let store = create_identity_reservation_store(&identity, settings)?;
    let mut runner = crate::worker::runner::SenpiSubprocessRunner::default();
    runner.admission_memory_root = identity
        .durable_root
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf);
    Ok(MemoryIdentityRuntime {
        identity,
        store,
        runner,
        sandbox: Default::default(),
        reconciliation: Default::default(),
        settled_runs_stamp: Default::default(),
    })
}
impl MemoryIdentityRuntime {
    /// A runtime over an existing reservation store (the CLI worker shares one store per identity).
    pub fn with_store(
        identity: MemoryIdentityContext,
        store: Arc<ReflectionReservationStore>,
    ) -> Self {
        Self {
            identity,
            store,
            runner: Default::default(),
            sandbox: Default::default(),
            reconciliation: Default::default(),
            settled_runs_stamp: Default::default(),
        }
    }

    pub async fn launch<
        F: std::future::Future<
                Output = Result<crate::worker::runner_types::ReflectionRunResult, String>,
            >,
    >(
        &self,
        mut run: memory_core::reflection::ReservedRun,
        mut launch: impl FnMut(memory_core::reflection::ReservedRun) -> F,
        warn: impl FnOnce(&str),
    ) {
        loop {
            // Every launch runs in a scope bound to its own run (pin `identity-runtime.ts`): the
            // trigger's scope survives only when it names this run's conversations, so launch facts
            // never bind to whichever session happens to be current.
            let scope = match crate::launch_facts::current_launch_scope() {
                Some(scope)
                    if crate::launch_facts::same_conversations(
                        &scope.conversation_ids,
                        &run.request.conversation_ids,
                    ) =>
                {
                    scope
                }
                _ => crate::launch_facts::LaunchScope {
                    conversation_ids: run.request.conversation_ids.clone(),
                    snapshot: None,
                },
            };
            match crate::launch_facts::with_launch_scope(&scope, launch(run)).await {
                Ok(result) => match result.launch {
                    Some(next) => run = next,
                    None => return,
                },
                Err(error) => {
                    warn(&error);
                    return;
                }
            }
        }
    }
    pub async fn reconcile(
        &self,
        now: &dyn Fn() -> i64,
        recovery: &dyn crate::worker::run_reconciliation::ReflectionRecoveryPort,
        launch: &dyn Fn(&memory_core::reflection::ReservedRun),
    ) -> Result<Vec<(String, String)>, String> {
        self.reconcile_with_signal(now, recovery, launch, None)
            .await
    }
    /// One identity-wide pass, including any already-admitted durable transition. Its first observer
    /// owns cancellation; an independent caller retries a foreign abort once. The flight is never
    /// cleared on timeout alone: a committed transition may still be finishing.
    pub async fn reconcile_with_signal(
        &self,
        now: &dyn Fn() -> i64,
        recovery: &dyn crate::worker::run_reconciliation::ReflectionRecoveryPort,
        launch: &dyn Fn(&memory_core::reflection::ReservedRun),
        signal: Option<&maho_ext_api::AbortSignal>,
    ) -> Result<Vec<(String, String)>, String> {
        self.reconcile_with_options(now, recovery, launch, signal, Default::default())
            .await
    }
    /// [`Self::reconcile_with_signal`] with options; `skip_unchanged` returns an empty result at once
    /// while the identity's latch holds.
    pub async fn reconcile_with_options(
        &self,
        now: &dyn Fn() -> i64,
        recovery: &dyn crate::worker::run_reconciliation::ReflectionRecoveryPort,
        launch: &dyn Fn(&memory_core::reflection::ReservedRun),
        signal: Option<&maho_ext_api::AbortSignal>,
        options: IdentityReconcileOptions,
    ) -> Result<Vec<(String, String)>, String> {
        use crate::worker::run_liveness::{OBSERVATION_ABORTED, throw_if_aborted};
        if options.skip_unchanged {
            let current = self.runs_stamp()?;
            if self
                .settled_runs_stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                == Some(&current)
            {
                return Ok(Vec::new());
            }
        }
        enum Joined {
            Drive(u64, tokio::sync::watch::Sender<Option<ReconcileOutcome>>),
            Join(
                tokio::sync::watch::Receiver<Option<ReconcileOutcome>>,
                Option<maho_ext_api::AbortSignal>,
            ),
        }
        let mut attempt = 0;
        loop {
            throw_if_aborted(signal)?;
            // Join the flight in progress, or become its driver. The first attempt joins; a
            // foreign-abort retry takes the shared slot itself under the caller's OWN signal
            // (upstream `attempt > 0` branch, #11277): it never joins a third caller's flight.
            let joined = {
                let mut slot = self
                    .reconciliation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match slot.as_ref() {
                    Some(flight) if attempt == 0 => {
                        Joined::Join(flight.done.clone(), flight.signal.clone())
                    }
                    Some(flight) => {
                        // A third caller opened this flight while the retry was waking up.
                        // Never take a live flight out of the slot (that would let a new caller
                        // drive a second concurrent pass): clone its done channel, wait for it
                        // below, then loop and drive only once the slot is observed empty.
                        Joined::Join(flight.done.clone(), flight.signal.clone())
                    }
                    None => {
                        let (publish, done) = tokio::sync::watch::channel(None);
                        let id = NEXT_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        *slot = Some(ReconcileFlight {
                            id,
                            signal: signal.cloned(),
                            done,
                        });
                        Joined::Drive(id, publish)
                    }
                }
            };
            let outcome = match joined {
                Joined::Drive(id, publish) => {
                    // Clears the flight even when the driver future is dropped mid-pass; joiners then
                    // see the closed channel as a cancelled flight.
                    let _clear = ClearFlight {
                        slot: &self.reconciliation,
                        id,
                    };
                    // The caller that opens a flight decides how it meets a held scheduler lock; a
                    // joiner shares it.
                    let outcome = self
                        .drive_reconcile(
                            now,
                            recovery,
                            launch,
                            signal,
                            options.on_scheduler_contention,
                        )
                        .await;
                    drop(_clear);
                    let _ = publish.send(Some(outcome.clone()));
                    // The flight's owner reports what the pass did: a failure is not masked by its abort.
                    outcome.as_ref().map_err(Clone::clone)?;
                    outcome
                }
                Joined::Join(mut done, flight_signal) => {
                    let outcome = match done.wait_for(Option::is_some).await {
                        Ok(value) => value
                            .clone()
                            .unwrap_or_else(|| Err(OBSERVATION_ABORTED.to_owned())),
                        // The driver was dropped before publishing: it was cancelled, not finished.
                        Err(_) => Err(OBSERVATION_ABORTED.to_owned()),
                    };
                    // A foreign observer's abort is not this caller's: retry as its own flight.
                    // The retry always runs under the joiner's OWN signal (#11277): it waits for
                    // any flight a third caller opened meanwhile, then takes the shared slot
                    // itself, so a third caller's abort can never fail it.
                    let foreign_abort = outcome
                        .as_ref()
                        .is_err_and(|error| error == OBSERVATION_ABORTED)
                        && flight_signal
                            .as_ref()
                            .is_some_and(maho_ext_api::AbortSignal::is_aborted)
                        && signal.map(|own| own.is_aborted()) != Some(true);
                    if foreign_abort && attempt == 0 {
                        attempt += 1;
                        // Wait for a free slot: a third caller may have opened the next flight
                        // while this joiner was waking up; driving it under their signal would
                        // let their abort fail this caller.
                        let pending = {
                            let slot = self
                                .reconciliation
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            slot.as_ref().map(|flight| flight.done.clone())
                        };
                        if let Some(mut done) = pending {
                            // The third flight's outcome is not ours; any completion (or a
                            // dropped driver) frees the slot for the retry below.
                            let _settled = done.wait_for(Option::is_some).await;
                        }
                        throw_if_aborted(signal)?;
                        continue;
                    }
                    // A retry that waited on a third caller's flight still owes its own pass:
                    // that flight's outcome is not this caller's result.
                    if attempt > 0 {
                        continue;
                    }
                    outcome
                }
            };
            throw_if_aborted(signal)?;
            return outcome;
        }
    }
    /// The reservation files a reflection run is held through.
    fn reservation_paths(&self) -> [std::path::PathBuf; 2] {
        let reflection = &self.identity.identity_paths.reflection;
        [
            reflection.join("active.lock"),
            reflection.join("pending.json"),
        ]
    }
    /// The stamp the latch compares: the modification times of runs/ and of each reservation file,
    /// `None` for one that is absent.
    fn runs_stamp(&self) -> Result<RunsStamp, String> {
        let runs = self.identity.identity_paths.reflection.join("runs");
        std::iter::once(runs)
            .chain(self.reservation_paths())
            .map(|path| modified_at(&path))
            .collect()
    }
    async fn drive_reconcile(
        &self,
        now: &dyn Fn() -> i64,
        recovery: &dyn crate::worker::run_reconciliation::ReflectionRecoveryPort,
        launch: &dyn Fn(&memory_core::reflection::ReservedRun),
        signal: Option<&maho_ext_api::AbortSignal>,
        contention: SchedulerContention,
    ) -> Result<Vec<(String, String)>, String> {
        let stamp = self.runs_stamp()?;
        // A pass that does not settle clears the latch.
        *self
            .settled_runs_stamp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let unsettled_runs = std::cell::Cell::new(None);
        let on_pass_complete = |state: crate::worker::run_reconciliation::ReconcilePassState| {
            unsettled_runs.set(Some(state.unsettled_runs));
        };
        let outcome = self
            .drive_reconcile_pass(
                now,
                recovery,
                launch,
                signal,
                contention == SchedulerContention::Defer,
                &on_pass_complete,
            )
            .await;
        // A reservation another process took and then died holding changes no run directory, so a
        // pass that ends with one held never latches.
        let mut reserved = false;
        for path in self.reservation_paths() {
            reserved |= modified_at(&path)?.is_some();
        }
        if unsettled_runs.get() == Some(0) && !reserved {
            *self
                .settled_runs_stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stamp);
        }
        outcome
    }
    async fn drive_reconcile_pass(
        &self,
        now: &dyn Fn() -> i64,
        recovery: &dyn crate::worker::run_reconciliation::ReflectionRecoveryPort,
        launch: &dyn Fn(&memory_core::reflection::ReservedRun),
        signal: Option<&maho_ext_api::AbortSignal>,
        defer_on_scheduler_contention: bool,
        on_pass_complete: &dyn Fn(crate::worker::run_reconciliation::ReconcilePassState),
    ) -> Result<Vec<(String, String)>, String> {
        let identity = as_memory_identity(&self.identity);
        crate::worker::run_reconciliation::reconcile_reflection_runs_observed(
            &crate::worker::run_finalization_types::RunFinalizationContext {
                identity: &identity,
                reservation: self.store.as_ref(),
                launch: Some(launch),
                now_ms: now,
                receipts: None,
                warn: None,
            },
            recovery,
            None,
            defer_on_scheduler_contention,
            signal,
            Some(on_pass_complete),
        )
        .await
    }
}
fn modified_at(path: &std::path::Path) -> Result<Option<std::time::SystemTime>, String> {
    match std::fs::metadata(path) {
        Ok(metadata) => metadata
            .modified()
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}
pub fn create_identity_reservation_store(
    context: &MemoryIdentityContext,
    settings: &serde_json::Value,
) -> Result<Arc<ReflectionReservationStore>, String> {
    let config = crate::trigger_wiring::resolve_reflection_trigger_config(
        settings,
        Some(&context.identity),
    )?
    .config;
    let transcripts = context.identity_paths.transcripts.clone();
    Ok(Arc::new(ReflectionReservationStore::new(
        ReflectionReservationStoreOptions {
            identity: as_memory_identity(context),
            config,
            get_journal: Arc::new(move |conversation| {
                Ok(TranscriptJournal::new(TranscriptJournalOptions::new(
                    transcripts.join(conversation),
                )))
            }),
            create_run_id: Some(crate::reflection_run_id::create_reflection_run_id_factory(
                context.identity_paths.reflection.clone(),
                context.identity_paths.reflection_sessions.clone(),
                context.identity_paths.worktrees.clone(),
            )),
            now_iso: None,
            launcher_identity: None,
        },
    )))
}
impl crate::worker::runner_types::ReflectionReservationPort for ReflectionReservationStore {
    fn read_state(&self) -> Result<memory_core::reflection::ReservationState, String> {
        ReflectionReservationStore::read_state(self).map_err(|error| error.to_string())
    }
    fn read_state_with_wait(
        &self,
        wait_timeout_ms: Option<u64>,
    ) -> Result<memory_core::reflection::ReservationState, memory_core::reflection::ReservationError>
    {
        ReflectionReservationStore::read_state_with_wait(self, wait_timeout_ms)
    }
    fn complete(
        &self,
        run: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
    ) -> Result<memory_core::reflection::CompletionResult, String> {
        ReflectionReservationStore::complete(self, run, outcome).map_err(|error| error.to_string())
    }
    fn complete_with_options(
        &self,
        run: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
        options: memory_core::reflection::CompleteOptions,
    ) -> Result<memory_core::reflection::CompletionResult, String> {
        ReflectionReservationStore::complete_with_options(self, run, outcome, options)
            .map_err(|error| error.to_string())
    }
    fn complete_all_dropped(
        &self,
        run: &str,
        outcome: memory_core::reflection::ReflectionOutcome,
    ) -> Result<memory_core::reflection::CompletionResult, String> {
        ReflectionReservationStore::complete_with_park_options(
            self,
            run,
            outcome,
            memory_core::reflection::CompleteOptions::default(),
            None,
            true,
        )
        .map(|result| memory_core::reflection::CompletionResult {
            outcome: result.outcome,
            launch: result.launch,
        })
        .map_err(|error| error.to_string())
    }
    fn promote_pending(
        &self,
        wait_timeout_ms: Option<u64>,
    ) -> Result<Option<memory_core::reflection::ReservedRun>, String> {
        ReflectionReservationStore::promote_pending(self, wait_timeout_ms)
            .map_err(|error| error.to_string())
    }
    fn set_aside_pending(
        &self,
        is_stale: &crate::worker::run_finalization_types::StaleQueuePredicate<'_>,
        wait_timeout_ms: Option<u64>,
    ) -> Result<
        Option<memory_core::reflection::ReservedRun>,
        memory_core::reflection::ReservationError,
    > {
        ReflectionReservationStore::set_aside_pending(self, is_stale, wait_timeout_ms)
    }
    fn release_failed_launch(
        &self,
        run: &memory_core::reflection::ReservedRun,
    ) -> Result<(), String> {
        ReflectionReservationStore::release_failed_launch(self, run)
            .map_err(|error| error.to_string())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct SweepRecovery;
    impl crate::worker::run_reconciliation::ReflectionRecoveryPort for SweepRecovery {
        fn hostname(&self) -> String {
            "host".into()
        }
        fn pid_liveness(&self, _: u32) -> memory_core::locks::ProcessLiveness {
            memory_core::locks::ProcessLiveness::Dead
        }
        fn process_start(&self, _: u32) -> Option<String> {
            None
        }
        fn classify(
            &self,
            _: Option<u64>,
            _: Option<Option<&str>>,
        ) -> crate::worker::run_liveness::RunProcessVerdict {
            crate::worker::run_liveness::RunProcessVerdict::Absent
        }
        fn wait_outcome<'a>(
            &'a self,
            _: &'a std::path::Path,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn wait_until<'a>(
            &'a self,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn signal_group(&self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn fail(
            &self,
            _: &std::path::Path,
            _: &crate::worker::reservation_run_ledger::ReservationRunLedger,
            _: bool,
            _: bool,
        ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
        {
            Ok(None)
        }
        fn abandon(
            &self,
            _: &std::path::Path,
            _: &crate::worker::reservation_run_ledger::ReservationRunLedger,
        ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
        {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn the_component_reconcile_reclaims_an_orphan_and_preserves_the_reserved_live_run() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        std::fs::create_dir_all(&context.identity_paths.worktrees).unwrap();
        let repo =
            memory_core::git::GitMemoryRepo::open(&context.identity_paths.repo, "agent").unwrap();
        repo.init(Some(memory_core::git::InitializeGitRepoOptions::default()))
            .unwrap();
        let exec = repo.exec();
        let settings = crate::reflection_settings::resolve_memory_settings(None).unwrap();
        let runtime = create_identity_runtime(context.clone(), &settings).unwrap();
        let reserved = runtime
            .store
            .evaluate(
                "session",
                memory_core::reflection::ReflectionEvent::Manual {
                    focus: None,
                    recent_n: None,
                    conversation_ids: None,
                },
            )
            .unwrap()
            .expect("reserved run");
        assert_eq!(reserved.status, "active");
        let live = memory_core::reflection::create_reflection_worktree(
            &repo,
            &reserved.run.run_id,
            &context.identity_paths.worktrees,
            exec.as_ref(),
            None,
        )
        .unwrap();
        let orphan = memory_core::reflection::create_reflection_worktree(
            &repo,
            "run-gone",
            &context.identity_paths.worktrees,
            exec.as_ref(),
            None,
        )
        .unwrap();

        let now = || 4_000_000_000_000_i64;
        let launch = |_run: &memory_core::reflection::ReservedRun| {};
        let results = runtime.reconcile(&now, &SweepRecovery, &launch).await;

        assert_eq!(results, Ok(Vec::new()));
        assert!(!orphan.dir.exists());
        let gone = exec
            .run_in(
                &repo.dir,
                &[
                    "show-ref",
                    "--verify",
                    &format!("refs/heads/{}", orphan.branch),
                ],
            )
            .unwrap();
        assert_ne!(gone.code, 0);
        assert!(live.dir.exists());
        let kept = exec
            .run_in(
                &repo.dir,
                &[
                    "show-ref",
                    "--verify",
                    &format!("refs/heads/{}", live.branch),
                ],
            )
            .unwrap();
        assert_eq!(kept.code, 0);
        let cleanup = memory_core::reflection::discard_reflection_worktree(
            &repo,
            &live.dir,
            &live.branch,
            exec.as_ref(),
        );
        assert!(cleanup.worktree_removed && cleanup.branch_removed);
    }

    #[tokio::test]
    async fn the_component_reconcile_leaves_an_in_grace_orphan_untouched() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        std::fs::create_dir_all(&context.identity_paths.worktrees).unwrap();
        let repo =
            memory_core::git::GitMemoryRepo::open(&context.identity_paths.repo, "agent").unwrap();
        repo.init(Some(memory_core::git::InitializeGitRepoOptions::default()))
            .unwrap();
        let exec = repo.exec();
        let young = memory_core::reflection::create_reflection_worktree(
            &repo,
            "run-young",
            &context.identity_paths.worktrees,
            exec.as_ref(),
            None,
        )
        .unwrap();
        let settings = crate::reflection_settings::resolve_memory_settings(None).unwrap();
        let runtime = create_identity_runtime(context.clone(), &settings).unwrap();

        let now = || 0_i64;
        let launch = |_run: &memory_core::reflection::ReservedRun| {};
        let results = runtime.reconcile(&now, &SweepRecovery, &launch).await;

        assert_eq!(results, Ok(Vec::new()));
        assert!(young.dir.exists());
        let cleanup = memory_core::reflection::discard_reflection_worktree(
            &repo,
            &young.dir,
            &young.branch,
            exec.as_ref(),
        );
        assert!(cleanup.worktree_removed && cleanup.branch_removed);
    }
    fn latch_runtime(root: &std::path::Path) -> MemoryIdentityRuntime {
        let context = MemoryIdentityContext::new(
            "agent-test".into(),
            memory_core::identity::layout::build_identity_paths(root, "agent-test"),
            crate::binding::MemorySessionBinding {
                identity: "agent-test".into(),
                repo_path_hash: "hash".into(),
                bound_at: 1.0,
            },
        );
        let settings = crate::reflection_settings::resolve_memory_settings(None).unwrap();
        create_identity_runtime(context, &settings).unwrap()
    }

    /// Plants an ownerless completion temporary that every pass removes once it is a day old, so its
    /// survival tells whether a pass ran. The completions directory is outside the latch's stamp.
    fn plant_pass_probe(runtime: &MemoryIdentityRuntime, name: &str) -> std::path::PathBuf {
        let completions = runtime
            .identity
            .identity_paths
            .reflection
            .join("completions");
        std::fs::create_dir_all(&completions).unwrap();
        let probe = completions.join(format!(
            "{name}.json.tmp-0f1e2d3c-4b5a-6978-8a9b-0c1d2e3f4a5b"
        ));
        std::fs::write(&probe, b"{}").unwrap();
        probe
    }

    const SKIP_UNCHANGED: IdentityReconcileOptions = IdentityReconcileOptions {
        skip_unchanged: true,
        on_scheduler_contention: SchedulerContention::Defer,
    };

    #[tokio::test]
    async fn given_a_pass_that_left_every_run_reconciled_when_later_passes_may_skip_an_unchanged_identity_then_only_a_new_run_directory_starts_another_pass()
     {
        // given
        let root = tempfile::tempdir().unwrap();
        let runtime = latch_runtime(root.path());
        let runs = runtime.identity.identity_paths.reflection.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        let now = || 4_000_000_000_000_i64;
        let launch = |_run: &memory_core::reflection::ReservedRun| {};
        let first = plant_pass_probe(&runtime, "first");
        assert_eq!(
            runtime
                .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
                .await,
            Ok(Vec::new())
        );
        assert!(!first.exists(), "the first call runs a pass");

        // when
        let skipped = plant_pass_probe(&runtime, "skipped");
        assert_eq!(
            runtime
                .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
                .await,
            Ok(Vec::new())
        );

        // then
        assert!(skipped.exists(), "an unchanged identity is skipped");

        // when: a caller that needs a real pass, and then a new run directory
        assert_eq!(
            runtime
                .reconcile_with_options(&now, &SweepRecovery, &launch, None, Default::default())
                .await,
            Ok(Vec::new())
        );
        assert!(
            !skipped.exists(),
            "a caller without skip_unchanged runs a pass"
        );
        let after_new_run = plant_pass_probe(&runtime, "after-new-run");
        std::fs::create_dir(runs.join("run-new")).unwrap();
        // The completion sweep precedes the run directories, so the probe answers whatever the empty
        // run directory leads to.
        let _ = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
            .await;

        // then
        assert!(
            !after_new_run.exists(),
            "a new run directory starts another pass"
        );

        // when: the run directory goes away, the latch is set again, then another process reserves
        std::fs::remove_dir_all(runs.join("run-new")).unwrap();
        assert_eq!(
            runtime
                .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
                .await,
            Ok(Vec::new())
        );
        let latched = plant_pass_probe(&runtime, "latched");
        assert_eq!(
            runtime
                .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
                .await,
            Ok(Vec::new())
        );
        assert!(latched.exists(), "the latch is set again");
        // A reservation another process took and then died holding: no run directory was created.
        // The planted file is only the on-disk signal; a pass that reads it fails to parse it.
        let pending = runtime
            .identity
            .identity_paths
            .reflection
            .join("pending.json");
        std::fs::write(&pending, b"").unwrap();
        let reserved_pass = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
            .await;
        std::fs::remove_file(&pending).unwrap();

        // then: a pass ran and read the reservation instead of returning the latched empty result
        assert!(reserved_pass.is_err(), "{reserved_pass:?}");

        // when: a pass ends while a reservation is held
        let held = runtime
            .store
            .evaluate(
                "session",
                memory_core::reflection::ReflectionEvent::Manual {
                    focus: None,
                    recent_n: None,
                    conversation_ids: None,
                },
            )
            .unwrap()
            .expect("reserved run");
        assert_eq!(held.status, "active");
        // Inside the reservation's launch grace, so the pass leaves it held.
        let within_grace = || 0_i64;
        assert_eq!(
            runtime
                .reconcile_with_options(
                    &within_grace,
                    &SweepRecovery,
                    &launch,
                    None,
                    Default::default()
                )
                .await,
            Ok(Vec::new())
        );
        assert!(
            runtime
                .identity
                .identity_paths
                .reflection
                .join("active.lock")
                .exists()
        );
        let after_held = plant_pass_probe(&runtime, "after-held");
        // The completion sweep precedes whatever the pass decides about the aged reservation.
        let _ = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, SKIP_UNCHANGED)
            .await;

        // then: the latch was not set, so the next turn-end call runs a pass
        assert!(
            !after_held.exists(),
            "a pass that ended reserved never latches"
        );
    }

    #[tokio::test]
    async fn given_a_held_reflection_scheduler_lock_when_a_pass_beside_the_turn_reconciles_then_it_waits_for_the_lock_while_the_default_pass_defers()
     {
        // given
        let root = tempfile::tempdir().unwrap();
        let runtime = latch_runtime(root.path());
        let now = || 4_000_000_000_000_i64;
        let launch = |_run: &memory_core::reflection::ReservedRun| {};
        let locks = &runtime.identity.identity_paths.locks;
        std::fs::create_dir_all(locks).unwrap();
        let lock_path = memory_core::locks::reflection_scheduler_lock_path(locks);
        let reader =
            memory_core::locks::create_lock_record("reflection-scheduler", Default::default())
                .unwrap();
        memory_core::locks::acquire_lock(
            &lock_path,
            &reader,
            &memory_core::locks::AcquireLockOptions::default(),
        )
        .unwrap();
        let probe = plant_pass_probe(&runtime, "held");
        let waiting = IdentityReconcileOptions {
            skip_unchanged: false,
            on_scheduler_contention: SchedulerContention::Wait,
        };

        // when
        let deferred = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, Default::default())
            .await;
        let deferred_probe = probe.exists();
        // The holder never releases, so the waiting pass spends the lock's bounded wait and meets it.
        let waited = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, waiting)
            .await;
        memory_core::locks::release_lock(&lock_path, &reader).unwrap();
        let after_release = runtime
            .reconcile_with_options(&now, &SweepRecovery, &launch, None, waiting)
            .await;

        // then
        assert_eq!(deferred, Ok(Vec::new()), "the default pass defers");
        assert!(deferred_probe, "a deferred pass reconciles nothing");
        let error = waited.expect_err("the waiting pass does not defer");
        assert!(error.starts_with("Lock is held"), "{error}");
        assert_eq!(after_release, Ok(Vec::new()));
        assert!(
            !probe.exists(),
            "the waiting pass runs once the lock is free"
        );
    }

    #[test]
    fn native_store_reserves_manual_run_and_adapts_state() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let settings = crate::reflection_settings::resolve_memory_settings(None).unwrap();
        let store = create_identity_reservation_store(&context, &settings).unwrap();
        let result = store
            .evaluate(
                "session",
                memory_core::reflection::ReflectionEvent::Manual {
                    focus: None,
                    recent_n: None,
                    conversation_ids: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(result.status, "active");
        assert!(result.run.run_id.starts_with("reflection-run-"));
        let state =
            crate::worker::runner_types::ReflectionReservationPort::read_state(store.as_ref())
                .unwrap();
        assert_eq!(state.active.unwrap().run_id, result.run.run_id);
    }
    #[test]
    fn identity_preserves_paths_and_normalizes_slug() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "Agent One".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "Agent One"),
            crate::binding::MemorySessionBinding {
                identity: "Agent One".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let identity = as_memory_identity(&context);
        assert_eq!(identity.id, "Agent One");
        assert_eq!(identity.safe_slug, sanitize_to_slug("Agent One"));
        assert_eq!(identity.paths.repo, context.identity_paths.repo);
    }
    #[test]
    fn invalid_trigger_settings_fail_before_store_construction() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        assert!(create_identity_reservation_store(&context, &serde_json::Value::Null).is_err());
    }
    #[test]
    fn sandbox_pins_all_agent_directory_environment_aliases() {
        let root = tempfile::tempdir().unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            memory_core::identity::layout::build_identity_paths(root.path(), "agent"),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let mut sandbox = IdentitySandbox::default();
        let args = crate::worker::spawn_types::ReflectionSpawnArgs {
            memory_root: None,
            max_concurrent_runs: None,
            command: "child".into(),
            args: vec![],
            cwd: root.path().into(),
            env: std::collections::BTreeMap::from([
                ("MAHO_CODING_AGENT_DIR".into(), "/inherited/maho".into()),
                ("PI_CODING_AGENT_DIR".into(), "/inherited/pi".into()),
            ]),
            run_id: Some("run".into()),
            parent_session_file: None,
            attempt: 1,
            hard_deadline_at: 0.0,
            category: "quick".into(),
            conversation_ids: vec![],
            model: "fixture/model".into(),
            thinking: None,
            load_extensions: None,
            next_attempt: None,
            kind: None,
            trigger: None,
            origin: None,
            merge_policy: None,
            target_doc: None,
            system_token_budget: None,
            system_token_target: None,
            worktree: None,
            paths: crate::worker::spawn_types::ReflectionSpawnPaths {
                session_dir: root.path().into(),
                worktree: root.path().into(),
                git_common_dir: root.path().into(),
                transcript: root.path().into(),
                persona: root.path().into(),
                prompt: root.path().into(),
                commit_message: root.path().into(),
                skills_usage: None,
                memory_usage: None,
                dream_state: None,
                dream_policy: None,
                system_tokens: None,
                audit: None,
                dream_target: None,
            },
        };
        let result = sandbox
            .apply(
                IdentitySandboxInput {
                    identity: &context,
                    policy: crate::sandbox::SandboxPolicy::Off,
                    agent_dir: std::path::Path::new("/granted/agent"),
                    platform: "linux",
                    probe: None,
                },
                args,
                &|_| None,
                |_| {},
            )
            .unwrap();
        for name in maho_omo_agent_home::resolve_agent_home::AGENT_DIR_ENV_NAMES {
            assert_eq!(
                result.env.get(name).map(String::as_str),
                Some("/granted/agent")
            );
        }
    }

    #[cfg(unix)]
    fn reflection_spawn_args(
        root: &std::path::Path,
    ) -> crate::worker::spawn_types::ReflectionSpawnArgs {
        crate::worker::spawn_types::ReflectionSpawnArgs {
            memory_root: None,
            max_concurrent_runs: None,
            command: "/bin/sh".into(),
            args: vec![],
            cwd: root.into(),
            env: std::collections::BTreeMap::new(),
            run_id: Some("run".into()),
            parent_session_file: None,
            attempt: 1,
            hard_deadline_at: 0.0,
            category: "quick".into(),
            conversation_ids: vec![],
            model: "fixture/model".into(),
            thinking: None,
            load_extensions: None,
            next_attempt: None,
            kind: None,
            trigger: None,
            origin: None,
            merge_policy: None,
            target_doc: None,
            system_token_budget: None,
            system_token_target: None,
            worktree: None,
            paths: crate::worker::spawn_types::ReflectionSpawnPaths {
                session_dir: root.into(),
                worktree: root.into(),
                git_common_dir: root.into(),
                transcript: root.into(),
                persona: root.into(),
                prompt: root.into(),
                commit_message: root.into(),
                skills_usage: None,
                memory_usage: None,
                dream_state: None,
                dream_policy: None,
                system_tokens: None,
                audit: None,
                dream_target: None,
            },
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_degraded_bwrap_probe_is_rechecked_per_spawn_and_reported_only_on_change() {
        use crate::sandbox_bwrap_probe::SandboxUsability;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let agent_dir = root.path().join("agent-home");
        for dir in [
            &paths.worktrees,
            &paths.repo,
            &paths.reflection,
            &paths.reflection_sessions,
            &agent_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let probes = AtomicUsize::new(0);
        let probe = |_: &str| {
            if probes.fetch_add(1, Ordering::SeqCst) == 0 {
                SandboxUsability::Unusable {
                    reason: "smoke test timed out after 3000ms".into(),
                }
            } else {
                SandboxUsability::Usable
            }
        };
        let mut sandbox = IdentitySandbox::default();
        let mut reports: Vec<String> = Vec::new();
        let mut commands = Vec::new();

        for _ in 0..3 {
            let result = sandbox
                .apply(
                    IdentitySandboxInput {
                        identity: &context,
                        policy: crate::sandbox::SandboxPolicy::Auto,
                        agent_dir: &agent_dir,
                        platform: "linux",
                        probe: Some(&probe),
                    },
                    reflection_spawn_args(root.path()),
                    &|_| Some("/usr/bin/bwrap".into()),
                    |message| reports.push(message.to_string()),
                )
                .unwrap();
            commands.push(result.command);
        }

        assert_eq!(commands, ["/bin/sh", "/usr/bin/bwrap", "/usr/bin/bwrap"]);
        assert_eq!(
            reports,
            [
                "reflection sandbox unavailable on linux: bwrap cannot create a sandbox: smoke test timed out after 3000ms; running unsandboxed because policy is auto",
                SANDBOX_RESTORED_MESSAGE,
            ]
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_bwrap_probe_reason_logs_its_own_degraded_warning_and_a_repeat_logs_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        let agent_dir = root.path().join("agent-home");
        for dir in [
            &paths.worktrees,
            &paths.repo,
            &paths.reflection,
            &paths.reflection_sessions,
            &agent_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        // The one verdict the probe never caches is the timeout, so the second spawn re-probes and
        // gets the definitive (memoized) uid-map denial; the third sees the same reason again.
        let denied = "bwrap: setting up uid map: Permission denied";
        let memo = crate::sandbox_bwrap_probe::BwrapProbe::new();
        let smokes = AtomicUsize::new(0);
        let probe = |executable: &str| {
            memo.probe(executable, &|_| {
                if smokes.fetch_add(1, Ordering::SeqCst) == 0 {
                    crate::sandbox_bwrap_probe::BwrapSmokeResult {
                        timed_out: true,
                        ..Default::default()
                    }
                } else {
                    crate::sandbox_bwrap_probe::BwrapSmokeResult {
                        exit_code: Some(1),
                        stderr: denied.into(),
                        ..Default::default()
                    }
                }
            })
        };
        let mut sandbox = IdentitySandbox::default();
        let mut reports: Vec<String> = Vec::new();
        let mut commands = Vec::new();

        for _ in 0..3 {
            let result = sandbox
                .apply(
                    IdentitySandboxInput {
                        identity: &context,
                        policy: crate::sandbox::SandboxPolicy::Auto,
                        agent_dir: &agent_dir,
                        platform: "linux",
                        probe: Some(&probe),
                    },
                    reflection_spawn_args(root.path()),
                    &|_| Some("/usr/bin/bwrap".into()),
                    |message| reports.push(message.to_string()),
                )
                .unwrap();
            commands.push(result.command);
        }

        assert_eq!(commands, ["/bin/sh", "/bin/sh", "/bin/sh"]);
        assert_eq!(
            reports,
            [
                String::from(
                    "reflection sandbox unavailable on linux: bwrap cannot create a sandbox: smoke test timed out after 3000ms; running unsandboxed because policy is auto"
                ),
                format!(
                    "reflection sandbox unavailable on linux: bwrap cannot create a sandbox: smoke test exited 1: {denied}; running unsandboxed because policy is auto"
                ),
            ]
        );
        assert_eq!(smokes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_aborted_observer_stops_before_reconciling_and_a_clean_pass_leaves_no_flight() {
        let root = tempfile::tempdir().unwrap();
        let context = {
            let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
            crate::engine_session::prepare_memory_engine_session(
                "agent",
                &paths,
                Default::default(),
            )
            .unwrap();
            MemoryIdentityContext::new(
                "agent".into(),
                paths,
                crate::binding::MemorySessionBinding {
                    identity: "agent".into(),
                    repo_path_hash: "hash".into(),
                    bound_at: 0.0,
                },
            )
        };
        let runtime = create_identity_runtime(
            context,
            &crate::reflection_settings::resolve_memory_settings(None).unwrap(),
        )
        .unwrap();
        let now = || 4_000_000_000_000_i64;
        let launch = |_: &memory_core::reflection::ReservedRun| {};
        let signal = maho_ext_api::AbortSignal::default();
        signal.abort();
        let aborted = runtime
            .reconcile_with_signal(&now, &SweepRecovery, &launch, Some(&signal))
            .await;
        assert_eq!(
            aborted,
            Err(crate::worker::run_liveness::OBSERVATION_ABORTED.to_owned())
        );
        assert!(runtime.reconciliation.lock().unwrap().is_none());
        assert!(
            runtime
                .reconcile(&now, &SweepRecovery, &launch)
                .await
                .is_ok()
        );
        assert!(runtime.reconciliation.lock().unwrap().is_none());
    }

    /// The recovery port of the overlapping-observer test: the first outcome wait parks until the
    /// test releases it with a scripted result; every later wait returns at once.
    struct GatedRecovery {
        entered: tokio::sync::Notify,
        release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<(), String>>>>,
        waits: std::sync::atomic::AtomicUsize,
    }
    impl crate::worker::run_reconciliation::ReflectionRecoveryPort for GatedRecovery {
        fn hostname(&self) -> String {
            "host".into()
        }
        fn pid_liveness(&self, _: u32) -> memory_core::locks::ProcessLiveness {
            memory_core::locks::ProcessLiveness::Alive
        }
        fn process_start(&self, _: u32) -> Option<String> {
            None
        }
        fn classify(
            &self,
            _: Option<u64>,
            _: Option<Option<&str>>,
        ) -> crate::worker::run_liveness::RunProcessVerdict {
            crate::worker::run_liveness::RunProcessVerdict::Alive
        }
        fn wait_outcome<'a>(
            &'a self,
            _: &'a std::path::Path,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
            self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let gate = self.release.lock().unwrap().take();
            Box::pin(async move {
                match gate {
                    Some(gate) => {
                        self.entered.notify_one();
                        gate.await.expect("released")
                    }
                    None => Ok(()),
                }
            })
        }
        fn wait_until<'a>(
            &'a self,
            _: f64,
            _: Option<&'a maho_ext_api::AbortSignal>,
        ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn signal_group(&self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn fail(
            &self,
            _: &std::path::Path,
            _: &crate::worker::reservation_run_ledger::ReservationRunLedger,
            _: bool,
            _: bool,
        ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
        {
            Ok(None)
        }
        fn abandon(
            &self,
            _: &std::path::Path,
            _: &crate::worker::reservation_run_ledger::ReservationRunLedger,
        ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
        {
            Ok(None)
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Overlap {
        Manual,
        Different,
        Aborted,
        Shared,
        Success,
        Failure,
    }

    #[tokio::test]
    async fn overlapping_identity_observers_each_own_their_cancellation() {
        use crate::worker::run_liveness::OBSERVATION_ABORTED;
        for kind in [
            Overlap::Manual,
            Overlap::Different,
            Overlap::Aborted,
            Overlap::Shared,
            Overlap::Success,
            Overlap::Failure,
        ] {
            // Given: an identity whose one live run makes the reconcile pass wait on its outcome.
            let root = tempfile::tempdir().unwrap();
            let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
            crate::engine_session::prepare_memory_engine_session(
                "agent",
                &paths,
                Default::default(),
            )
            .unwrap();
            let run = paths.reflection.join("runs/run-1");
            std::fs::create_dir_all(&run).unwrap();
            crate::worker::run_artifacts::write_run_json_atomic(
                &run.join("ledger.json"),
                &serde_json::json!({"version":1,"runId":"run-1","kind":"reflection","trigger":"manual","startedAt":"now","hardDeadlineAt":100,"terminationGraceMs":5,"deadlineAt":105,"mergePolicy":"auto","worktreeDir":"missing","worktreeBranch":"memory/run","baseSha":"sha","gitFilePath":"missing/.git","gitFileSnapshot":"gitdir: missing","commonConfigPath":"config","commonConfigSnapshot":null,"pid":42,"processStart":"supervisor","childPid":43,"childProcessStart":"child"}),
                0o600,
            )
            .unwrap();
            let context = MemoryIdentityContext::new(
                "agent".into(),
                paths,
                crate::binding::MemorySessionBinding {
                    identity: "agent".into(),
                    repo_path_hash: "hash".into(),
                    bound_at: 0.0,
                },
            );
            let runtime = create_identity_runtime(
                context,
                &crate::reflection_settings::resolve_memory_settings(None).unwrap(),
            )
            .unwrap();
            let (release, gate) = tokio::sync::oneshot::channel();
            let recovery = GatedRecovery {
                entered: tokio::sync::Notify::new(),
                release: std::sync::Mutex::new(Some(gate)),
                waits: Default::default(),
            };
            // Past the ledger's deadlineAt (105): a live run still inside its deadline is skipped without waiting.
            let now = || 200_i64;
            let launch = |_: &memory_core::reflection::ReservedRun| {};
            let controller = maho_ext_api::AbortSignal::default();
            let joiner = maho_ext_api::AbortSignal::default();
            let second_signal = match kind {
                Overlap::Manual => None,
                Overlap::Shared => Some(&controller),
                _ => Some(&joiner),
            };
            // When: the first observer owns the flight and a second joins it before it settles.
            let first = runtime.reconcile_with_signal(&now, &recovery, &launch, Some(&controller));
            let second = async {
                recovery.entered.notified().await;
                let second = runtime.reconcile_with_signal(&now, &recovery, &launch, second_signal);
                tokio::pin!(second);
                tokio::select! {
                    biased;
                    _ = &mut second => panic!("the joiner settled before the flight"),
                    () = std::future::ready(()) => {}
                }
                if matches!(kind, Overlap::Aborted) {
                    joiner.abort();
                }
                if !matches!(kind, Overlap::Success) {
                    controller.abort();
                }
                let scripted = match kind {
                    Overlap::Failure => Err("reservation read failed".to_owned()),
                    _ => Ok(()),
                };
                release.send(scripted).unwrap();
                second.await
            };
            let (first, second) = tokio::join!(first, second);
            // Then
            let aborted = Err(OBSERVATION_ABORTED.to_owned());
            let failure = Err("reservation read failed".to_owned());
            let expected_first = match kind {
                Overlap::Success => Ok(vec![]),
                Overlap::Failure => failure.clone(),
                _ => aborted.clone(),
            };
            let expected_second = match kind {
                Overlap::Shared | Overlap::Aborted => aborted,
                Overlap::Failure => failure,
                _ => Ok(vec![]),
            };
            assert_eq!(first, expected_first, "{kind:?} first");
            assert_eq!(second, expected_second, "{kind:?} second");
            let passes = match kind {
                Overlap::Manual | Overlap::Different => 2,
                _ => 1,
            };
            assert_eq!(
                recovery.waits.load(std::sync::atomic::Ordering::SeqCst),
                passes,
                "{kind:?} passes"
            );
            assert!(
                runtime.reconciliation.lock().unwrap().is_none(),
                "{kind:?} flight"
            );
            assert!(
                runtime.reconcile(&now, &recovery, &launch).await.is_ok(),
                "{kind:?} later pass"
            );
        }
    }

    /// #11277: a foreign-abort retry runs under its OWN signal even when a third caller's flight
    /// also aborts underneath it: owner aborts flight 1, the claimer (joined) claims flight 2
    /// and aborts too, and the late joiner must still complete its own pass.
    #[tokio::test(flavor = "current_thread")]
    async fn foreign_abort_retry_survives_a_third_callers_abort_under_its_own_signal() {
        use crate::worker::run_liveness::OBSERVATION_ABORTED;
        let root = tempfile::tempdir().unwrap();
        let paths = memory_core::identity::layout::build_identity_paths(root.path(), "agent");
        crate::engine_session::prepare_memory_engine_session("agent", &paths, Default::default())
            .unwrap();
        let run = paths.reflection.join("runs/run-1");
        std::fs::create_dir_all(&run).unwrap();
        crate::worker::run_artifacts::write_run_json_atomic(
            &run.join("ledger.json"),
            &serde_json::json!({"version":1,"runId":"run-1","kind":"reflection","trigger":"manual","startedAt":"now","hardDeadlineAt":100,"terminationGraceMs":5,"deadlineAt":105,"mergePolicy":"auto","worktreeDir":"missing","worktreeBranch":"memory/run","baseSha":"sha","gitFilePath":"missing/.git","gitFileSnapshot":"gitdir: missing","commonConfigPath":"config","commonConfigSnapshot":null,"pid":42,"processStart":"supervisor","childPid":43,"childProcessStart":"child"}),
            0o600,
        )
        .unwrap();
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths,
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let runtime = create_identity_runtime(
            context,
            &crate::reflection_settings::resolve_memory_settings(None).unwrap(),
        )
        .unwrap();
        // Two gated waits: flight 1 (owner) and flight 2 (claimer retry) park until released.
        let recovery = GatedRecovery {
            entered: tokio::sync::Notify::new(),
            release: std::sync::Mutex::new(None),
            waits: Default::default(),
        };
        let (gate1_tx, gate1_rx) = tokio::sync::oneshot::channel();
        *recovery.release.lock().unwrap() = Some(gate1_rx);
        // Flight 2 (the claimer's retry) parks on gate2 until released below.
        let (gate2_tx, gate2_rx) = tokio::sync::oneshot::channel();
        let gate2_pending = std::sync::Arc::new(std::sync::Mutex::new(Some(gate2_rx)));
        let owner = maho_ext_api::AbortSignal::default();
        let claimer = maho_ext_api::AbortSignal::default();
        let late = maho_ext_api::AbortSignal::default();

        /// The claimer's retry gate: flight 2 parks here until the test releases it.
        type SecondGate = std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<(), String>>>>,
        >;
        struct TwoGateRecovery {
            inner: GatedRecovery,
            second: SecondGate,
        }
        impl crate::worker::run_reconciliation::ReflectionRecoveryPort for TwoGateRecovery {
            fn hostname(&self) -> String {
                self.inner.hostname()
            }
            fn pid_liveness(&self, pid: u32) -> memory_core::locks::ProcessLiveness {
                self.inner.pid_liveness(pid)
            }
            fn process_start(&self, pid: u32) -> Option<String> {
                self.inner.process_start(pid)
            }
            fn classify(
                &self,
                pid: Option<u64>,
                start: Option<Option<&str>>,
            ) -> crate::worker::run_liveness::RunProcessVerdict {
                self.inner.classify(pid, start)
            }
            fn wait_outcome<'a>(
                &'a self,
                _: &'a std::path::Path,
                _: f64,
                _: Option<&'a maho_ext_api::AbortSignal>,
            ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
                let gate = self
                    .inner
                    .release
                    .lock()
                    .unwrap()
                    .take()
                    .or_else(|| self.second.lock().unwrap().take());
                self.inner
                    .waits
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    match gate {
                        Some(gate) => gate.await.expect("released"),
                        None => Ok(()),
                    }
                })
            }
            fn wait_until<'a>(
                &'a self,
                deadline: f64,
                signal: Option<&'a maho_ext_api::AbortSignal>,
            ) -> crate::worker::run_reconciliation::ReconcileFuture<'a> {
                self.inner.wait_until(deadline, signal)
            }
            fn signal_group(&self, pid: u64, signal: &str) -> Result<(), String> {
                self.inner.signal_group(pid, signal)
            }
            fn fail(
                &self,
                path: &std::path::Path,
                ledger: &crate::worker::reservation_run_ledger::ReservationRunLedger,
                a: bool,
                b: bool,
            ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
            {
                self.inner.fail(path, ledger, a, b)
            }
            fn abandon(
                &self,
                path: &std::path::Path,
                ledger: &crate::worker::reservation_run_ledger::ReservationRunLedger,
            ) -> Result<Option<crate::worker::run_finalization_types::ReservationRunResult>, String>
            {
                self.inner.abandon(path, ledger)
            }
        }
        let port = TwoGateRecovery {
            inner: recovery,
            second: gate2_pending,
        };
        // Deterministic schedule: the three callers are polled by hand, in the upstream order,
        // instead of racing as spawned tasks. Every await on this path goes through the test
        // port (gate oneshots or immediate waits), so one poll always runs a caller up to its
        // next gate or to completion. (As spawned tasks, the claimer and the late joiner both
        // wake on flight 1's publish and either may drive flight 2 first — the late one then
        // finishes on flight 2 and only two passes run, which made this test flaky.)
        fn poll_once<F: std::future::Future>(
            future: std::pin::Pin<&mut F>,
        ) -> std::task::Poll<F::Output> {
            future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        }
        let waits = || port.inner.waits.load(std::sync::atomic::Ordering::SeqCst);
        let flight_open = || runtime.reconciliation.lock().unwrap().is_some();
        let now = || 200_i64;
        let launch = |_: &memory_core::reflection::ReservedRun| {};
        let mut first =
            std::pin::pin!(runtime.reconcile_with_signal(&now, &port, &launch, Some(&owner)));
        let mut second =
            std::pin::pin!(runtime.reconcile_with_signal(&now, &port, &launch, Some(&claimer)));
        let mut third =
            std::pin::pin!(runtime.reconcile_with_signal(&now, &port, &launch, Some(&late)));

        // The owner drives flight 1 and parks on gate1; the claimer, then the late caller, join it.
        assert!(
            poll_once(first.as_mut()).is_pending(),
            "owner parks on gate1"
        );
        assert_eq!(waits(), 1);
        assert!(
            poll_once(second.as_mut()).is_pending(),
            "claimer joins flight 1"
        );
        assert!(
            poll_once(third.as_mut()).is_pending(),
            "late joins flight 1"
        );
        assert_eq!(waits(), 1, "joiners do not drive their own pass");

        // The owner aborts: flight 1 publishes its abort and the owner reports it.
        owner.abort();
        assert!(gate1_tx.send(Ok(())).is_ok());
        let std::task::Poll::Ready(first) = poll_once(first.as_mut()) else {
            panic!("owner finishes once gate1 opens");
        };
        assert_eq!(first, Err(OBSERVATION_ABORTED.to_owned()), "owner");
        assert!(!flight_open(), "flight 1 cleared");

        // The claimer sees a foreign abort and retries under its own signal: flight 2 on gate2.
        assert!(
            poll_once(second.as_mut()).is_pending(),
            "claimer drives flight 2"
        );
        assert_eq!(waits(), 2);
        // The late caller also sees the foreign abort, but must wait for flight 2 rather than
        // join it or open a concurrent pass: the slot keeps flight 2, no third pass starts.
        assert!(
            poll_once(third.as_mut()).is_pending(),
            "late waits for flight 2"
        );
        assert_eq!(waits(), 2, "no concurrent pass while flight 2 runs");
        assert!(flight_open(), "flight 2 stays in the single-flight slot");

        // The claimer aborts flight 2. Its abort fails only the claimer.
        claimer.abort();
        assert!(gate2_tx.send(Ok(())).is_ok());
        let std::task::Poll::Ready(second) = poll_once(second.as_mut()) else {
            panic!("claimer finishes once gate2 opens");
        };
        assert_eq!(second, Err(OBSERVATION_ABORTED.to_owned()), "claimer");

        // The late caller then drives its own pass under its own signal and completes.
        let std::task::Poll::Ready(third) = poll_once(third.as_mut()) else {
            panic!("late caller runs its own pass once flight 2 settles");
        };
        assert!(
            third.is_ok(),
            "late joiner completes under its own signal: {third:?}"
        );
        assert_eq!(
            waits(),
            3,
            "owner, claimer retry and late retry each drove exactly one pass"
        );
        assert!(!flight_open(), "flight cleared");
    }

    #[cfg(unix)]
    #[test]
    fn reflection_sandbox_protects_memory_root_under_a_writable_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let canonical = root.path().canonicalize().unwrap();
        let omo = canonical.join("home/.omo");
        let memory_root = omo.join("memory");
        let paths = memory_core::identity::layout::build_identity_paths(&memory_root, "agent");
        let agent_dir = omo.join("agent");
        for dir in [
            &agent_dir,
            &paths.worktrees,
            &paths.repo,
            &paths.reflection,
            &paths.reflection_sessions,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let context = MemoryIdentityContext::new(
            "agent".into(),
            paths.clone(),
            crate::binding::MemorySessionBinding {
                identity: "agent".into(),
                repo_path_hash: "hash".into(),
                bound_at: 0.0,
            },
        );
        let mut sandbox = IdentitySandbox::default();
        let mut args = reflection_spawn_args(&canonical);
        args.env
            .insert("XDG_CONFIG_HOME".into(), omo.to_string_lossy().into_owned());
        let result = sandbox
            .apply(
                IdentitySandboxInput {
                    identity: &context,
                    policy: crate::sandbox::SandboxPolicy::Required,
                    agent_dir: &agent_dir,
                    platform: "linux",
                    probe: None,
                },
                args,
                &|_| Some("/usr/bin/bwrap".into()),
                |_| {},
            )
            .unwrap();
        let canonical = |path: &std::path::Path| {
            memory_core::support::paths::strip_verbatim_prefix(&path.canonicalize().unwrap())
        };
        let args = result.args.join(" ");
        let at = |flag: &str, path: &std::path::Path| {
            let path = canonical(path).to_string_lossy().into_owned();
            args.find(&format!("{flag} {path} {path}"))
        };
        let home = at("--bind", &omo).expect("writable ancestor");
        let store = at("--ro-bind", &memory_root).expect("memory root");
        let run = at("--bind", &paths.worktrees).expect("worktrees");
        assert!(home < store && store < run, "{args}");
        assert!(at("--bind", &agent_dir).is_none(), "{args}");
    }
}
