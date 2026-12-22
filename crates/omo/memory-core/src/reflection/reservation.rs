//! File-backed reflection reservations, ported from `reflection/reservation.ts`.
// allow: SIZE_OK — one scheduler lock owns the reservation lifecycle and its file operations.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::identity::resolve::MemoryIdentity;
use crate::journal::store::TranscriptJournal;
use crate::locks::acquire::{
    AcquireLockError, AcquireLockOptions, LockContentionError, WithLockError, with_lock,
};
use crate::locks::domains::reflection_scheduler_lock_path;
use crate::locks::lock_record::{CreateLockRecordOptions, create_lock_record};
use crate::locks::process_identity::get_process_start_identity;
use crate::support::host::hostname;
use crate::support::random::random_uuid;
use crate::support::time::{format_rfc3339_millis, now_iso, now_millis, parse_rfc3339};

use super::machine::{
    CapturedConversation, CompleteOptions, EvaluationAction, JournalSnapshot, MachineState,
    ReflectionEvent, ReflectionOutcome, ReflectionRequest, ReflectionTrigger, ReservationState,
    ReservedRun, TriggerConfig, complete_transition, evaluate_transitions, promote_transition,
    reserve_transition,
};
use super::park::{
    ReflectionFailureSignal, ReflectionParkGate, ReflectionParkState, gate_reflection_request,
    is_automatic_reflection_request, mark_reflection_probe,
};
use super::park_file::{
    PARK_FILENAME, ReflectionParkFile, ReflectionParkTransition, unlink_if_present,
};
use super::run_id_high_water::{record_reflection_run_id_mark, reflection_run_number};

/// Resolves the transcript journal for a session id.
pub type GetJournal =
    Arc<dyn Fn(&str) -> Result<TranscriptJournal, ReservationError> + Send + Sync>;

/// Identity details of the launcher recorded on an active reflection run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectionLauncherIdentity {
    pub pid: u32,
    pub hostname: String,
    /// Domain-separated machine hash (`launcher-host.ts`), or `None` on a platform with no id.
    pub machine_id: Option<String>,
    pub process_start: Option<String>,
}

/// Configuration options for instantiating the reflection reservation store.
pub struct ReflectionReservationStoreOptions {
    pub identity: MemoryIdentity,
    pub config: TriggerConfig,
    pub get_journal: GetJournal,
    pub create_run_id: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    pub now_iso: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    pub launcher_identity: Option<Arc<dyn Fn() -> ReflectionLauncherIdentity + Send + Sync>>,
}

/// Outcome of attempting to reserve a reflection run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationResult {
    pub status: String,
    pub run: ReservedRun,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReservationDecision {
    Reserved(ReservationResult),
    Parked {
        park: ReflectionParkState,
        next_probe_at: String,
    },
}

/// Result returned upon completing an active reflection run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResult {
    pub outcome: ReflectionOutcome,
    pub launch: Option<ReservedRun>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletionWithPark {
    pub outcome: ReflectionOutcome,
    pub launch: Option<ReservedRun>,
    pub park: ReflectionParkTransition,
}

/// Errors raised during reservation lifecycle operations.
#[derive(Debug)]
pub enum ReservationError {
    Lock(String),
    Contention(Box<LockContentionError>),
    Io(std::io::Error),
    CorruptState(String),
    TransitionFailed(String),
    Journal(String),
    Aborted,
}

impl fmt::Display for ReservationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lock(msg) => write!(formatter, "scheduler lock error: {msg}"),
            Self::Contention(err) => err.fmt(formatter),
            Self::Io(err) => write!(formatter, "reservation store io error: {err}"),
            Self::CorruptState(msg) => write!(formatter, "corrupt reservation state: {msg}"),
            Self::TransitionFailed(msg) => write!(formatter, "transition failed: {msg}"),
            Self::Journal(msg) => write!(formatter, "journal error: {msg}"),
            Self::Aborted => write!(formatter, "The operation was aborted"),
        }
    }
}

impl std::error::Error for ReservationError {}

impl From<std::io::Error> for ReservationError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// File-backed persistent reservation store coordinating exclusive active and single pending runs.
pub struct ReflectionReservationStore {
    identity: MemoryIdentity,
    config: TriggerConfig,
    active_path: PathBuf,
    pending_path: PathBuf,
    scheduler_lock_path: PathBuf,
    get_journal: GetJournal,
    create_run_id: Arc<dyn Fn() -> String + Send + Sync>,
    now_iso: Arc<dyn Fn() -> String + Send + Sync>,
    launcher_identity: Arc<dyn Fn() -> ReflectionLauncherIdentity + Send + Sync>,
}

impl ReflectionReservationStore {
    /// Constructs a new reflection reservation store for the given memory identity.
    pub fn new(options: ReflectionReservationStoreOptions) -> Self {
        let active_path = options.identity.paths.reflection.join("active.lock");
        let pending_path = options.identity.paths.reflection.join("pending.json");
        let scheduler_lock_path = reflection_scheduler_lock_path(&options.identity.paths.locks);

        Self {
            identity: options.identity,
            config: options.config,
            active_path,
            pending_path,
            scheduler_lock_path,
            get_journal: options.get_journal,
            create_run_id: options
                .create_run_id
                .unwrap_or_else(|| Arc::new(random_uuid)),
            now_iso: options.now_iso.unwrap_or_else(|| Arc::new(now_iso)),
            launcher_identity: options
                .launcher_identity
                .unwrap_or_else(|| Arc::new(default_launcher_identity)),
        }
    }

    /// Evaluates a boundary event and reserves reflection if triggered.
    pub fn evaluate(
        &self,
        conversation_id: &str,
        event: ReflectionEvent,
    ) -> Result<Option<ReservationResult>, ReservationError> {
        Ok(match self.evaluate_with_park(conversation_id, event)? {
            Some(ReservationDecision::Reserved(result)) => Some(result),
            Some(ReservationDecision::Parked { .. }) | None => None,
        })
    }

    pub fn evaluate_with_park(
        &self,
        conversation_id: &str,
        event: ReflectionEvent,
    ) -> Result<Option<ReservationDecision>, ReservationError> {
        let journal = (self.get_journal)(conversation_id)?;
        if event == ReflectionEvent::CompactionAccepted {
            journal
                .set_pending_compaction(true)
                .map_err(|e| ReservationError::Journal(e.to_string()))?;
            return Ok(None);
        }

        let state = journal
            .get_state()
            .map_err(|e| ReservationError::Journal(e.to_string()))?;
        let reservation = self.read_state()?;
        let evaluated = evaluate_transitions(
            MachineState {
                journal: JournalSnapshot {
                    conversation_id: conversation_id.to_string(),
                    state,
                    snapshot: None,
                },
                reservation,
                config: self.config.clone(),
            },
            event,
        );

        let request = match evaluated.action {
            EvaluationAction::Reserve(r) => r,
            EvaluationAction::None => return Ok(None),
        };

        let park = ReflectionParkFile::new(&self.identity.paths.reflection).read()?;
        if let ReflectionParkGate::Parked { next_probe_at } =
            gate_reflection_request(&park, &request, &(self.now_iso)())
                .map_err(|error| ReservationError::CorruptState(error.to_string()))?
        {
            return Ok(Some(ReservationDecision::Parked {
                park,
                next_probe_at,
            }));
        }

        let mut snapshots = Vec::new();
        for id in &request.conversation_ids {
            let j = (self.get_journal)(id)?;
            if let Some(snap) = j
                .capture_reflection_snapshot(None)
                .map_err(|e| ReservationError::Journal(e.to_string()))?
            {
                snapshots.push(CapturedConversation {
                    conversation_id: id.clone(),
                    snapshot: snap,
                });
            }
        }

        let full_request = ReflectionRequest {
            snapshots,
            ..request
        };

        self.try_reserve_with_park(full_request, None).map(Some)
    }

    /// Attempts to reserve an active slot or merges into the pending queue.
    ///
    /// This compatibility path cannot represent a parked result; callers needing the park gate
    /// must use `try_reserve_with_park`.
    ///
    /// `cancellation` is the pinned `AbortSignal` seam: a probe that returns true once the caller
    /// aborted. It is checked before the lock record, before reading state, before writing state,
    /// and while waiting for the scheduler lock, matching the pinned `throwIfAborted()` order.
    pub fn try_reserve(
        &self,
        request: ReflectionRequest,
        cancellation: Option<&dyn Fn() -> bool>,
    ) -> Result<ReservationResult, ReservationError> {
        self.locked(None, cancellation, || {
            throw_if_aborted(cancellation)?;
            self.reserve_unlocked(request, cancellation, None)
        })
    }

    pub fn try_reserve_with_park(
        &self,
        request: ReflectionRequest,
        cancellation: Option<&dyn Fn() -> bool>,
    ) -> Result<ReservationDecision, ReservationError> {
        self.locked(None, cancellation, || {
            throw_if_aborted(cancellation)?;
            let now = (self.now_iso)();
            let park_file = ReflectionParkFile::new(&self.identity.paths.reflection);
            let park = park_file.read()?;
            let gate = gate_reflection_request(&park, &request, &now)
                .map_err(|error| ReservationError::CorruptState(error.to_string()))?;
            if let ReflectionParkGate::Parked { ref next_probe_at } = gate {
                return Ok(ReservationDecision::Parked {
                    park,
                    next_probe_at: next_probe_at.clone(),
                });
            }
            let probe =
                (gate == ReflectionParkGate::Probe).then_some((&park_file, &park, now.as_str()));
            self.reserve_unlocked(request, cancellation, probe)
                .map(ReservationDecision::Reserved)
        })
    }

    fn reserve_unlocked(
        &self,
        request: ReflectionRequest,
        cancellation: Option<&dyn Fn() -> bool>,
        probe: Option<(&ReflectionParkFile, &ReflectionParkState, &str)>,
    ) -> Result<ReservationResult, ReservationError> {
        let run_id = (self.create_run_id)();
        throw_if_aborted(cancellation)?;
        let current = self.read_state_unlocked()?;
        throw_if_aborted(cancellation)?;
        let (mut transition_state, result_kind) = reserve_transition(current, request, run_id);

        if result_kind == "active"
            && let Some(active) = &mut transition_state.active
        {
            self.stamp_launch_owner(active);
        }

        throw_if_aborted(cancellation)?;
        if result_kind == "active"
            && let Some((park_file, park, now)) = probe
        {
            park_file.write(&mark_reflection_probe(park, now))?;
        }
        self.write_state_unlocked(&transition_state)?;

        let run = if result_kind == "active" {
            transition_state
                .active
                .ok_or_else(|| ReservationError::TransitionFailed("No active run".to_string()))?
        } else {
            transition_state
                .pending
                .ok_or_else(|| ReservationError::TransitionFailed("No pending run".to_string()))?
        };
        Ok(ReservationResult {
            status: result_kind.to_string(),
            run,
        })
    }

    /// Completes an active reflection run, updating journals and promoting pending runs.
    pub fn complete(
        &self,
        run_id: &str,
        outcome: ReflectionOutcome,
    ) -> Result<CompletionResult, ReservationError> {
        self.complete_with_options(run_id, outcome, CompleteOptions::default())
    }

    /// Completes an active run, optionally leaving pending work unpromoted.
    pub fn complete_with_options(
        &self,
        run_id: &str,
        outcome: ReflectionOutcome,
        options: CompleteOptions,
    ) -> Result<CompletionResult, ReservationError> {
        let result = self.complete_with_park(run_id, outcome, options, None)?;
        Ok(CompletionResult {
            outcome: result.outcome,
            launch: result.launch,
        })
    }

    pub fn complete_with_park(
        &self,
        run_id: &str,
        outcome: ReflectionOutcome,
        options: CompleteOptions,
        failure: Option<&ReflectionFailureSignal>,
    ) -> Result<CompletionWithPark, ReservationError> {
        self.complete_with_park_options(run_id, outcome, options, failure, false)
    }

    pub fn complete_with_park_options(
        &self,
        run_id: &str,
        outcome: ReflectionOutcome,
        options: CompleteOptions,
        failure: Option<&ReflectionFailureSignal>,
        all_entries_dropped: bool,
    ) -> Result<CompletionWithPark, ReservationError> {
        self.locked(Some(run_id), None, || {
            let current = self.read_state_unlocked()?;
            let park_file = ReflectionParkFile::new(&self.identity.paths.reflection);
            let mut conversation_ids = BTreeSet::new();
            if let Some(a) = &current.active {
                conversation_ids.extend(a.request.conversation_ids.iter().cloned());
            }
            if let Some(p) = &current.pending {
                conversation_ids.extend(p.request.conversation_ids.iter().cloned());
            }

            let mut journals = BTreeMap::new();
            let mut snapshots = BTreeMap::new();
            for id in conversation_ids {
                let journal = (self.get_journal)(&id)?;
                let state = journal
                    .get_state()
                    .map_err(|e| ReservationError::Journal(e.to_string()))?;
                snapshots.insert(
                    id.clone(),
                    JournalSnapshot {
                        conversation_id: id.clone(),
                        state,
                        snapshot: None,
                    },
                );
                journals.insert(id, journal);
            }

            // Captured before `complete_transition` consumes the state: the dream state write is
            // driven by the completing run's trigger (pin `reservation.ts:107`).
            let active_run = current.active.clone();
            let dream_trigger = active_run
                .as_ref()
                .is_some_and(|active| active.request.trigger == ReflectionTrigger::Dream);

            let transition =
                complete_transition(current, run_id, outcome, &snapshots, &self.config, options)
                    .map_err(ReservationError::TransitionFailed)?;

            let succeeded = matches!(
                outcome,
                ReflectionOutcome::Merged | ReflectionOutcome::NoChanges
            );
            // Upstream journals non-success step and compaction runs, including parent_dirty;
            // the separate park policy excludes parent_dirty and includes automatic dreams.
            if !succeeded
                && let Some(active) = &active_run
                && !matches!(
                    active.request.trigger,
                    ReflectionTrigger::Manual | ReflectionTrigger::Dream
                )
            {
                for id in &active.request.conversation_ids {
                    if let Some(journal) = journals.get(id) {
                        journal
                            .record_reflection_failure()
                            .map_err(|error| ReservationError::Journal(error.to_string()))?;
                    }
                }
            }

            for captured in &transition.finalize {
                if let Some(journal) = journals.get(&captured.conversation_id) {
                    journal
                        .finalize_reflection(&captured.snapshot, true)
                        .map_err(|e| ReservationError::Journal(e.to_string()))?;
                }
            }

            for id in &transition.clear_pending_compaction {
                if let Some(journal) = journals.get(id) {
                    journal
                        .set_pending_compaction(false)
                        .map_err(|e| ReservationError::Journal(e.to_string()))?;
                }
            }

            if succeeded && dream_trigger {
                write_dream_state(&self.identity.paths.runtime, &(self.now_iso)(), run_id)?;
            }

            let park = park_file.transition_with_drop(
                active_run.as_ref(),
                run_id,
                outcome,
                failure,
                all_entries_dropped,
                &(self.now_iso)(),
            )?;
            let mut next_state = transition.state;
            let mut launch = transition.launch;
            if park.parked
                && launch
                    .as_ref()
                    .is_some_and(|run| is_automatic_reflection_request(&run.request))
            {
                launch = None;
                next_state.active = None;
            }
            if let Some(promoted) = &mut launch {
                self.stamp_launch_owner(promoted);
                next_state.active = Some(promoted.clone());
            }

            self.write_state_unlocked(&next_state)?;

            Ok(CompletionWithPark {
                outcome,
                launch,
                park,
            })
        })
    }

    /// Releases an unlaunched run without changing its journals, pending work, or park state.
    pub fn defer_completion(
        &self,
        run_id: &str,
        outcome: ReflectionOutcome,
    ) -> Result<CompletionWithPark, ReservationError> {
        self.locked(Some(run_id), None, || {
            let current = self.read_state_unlocked()?;
            if current.active.as_ref().map(|run| run.run_id.as_str()) != Some(run_id) {
                return Err(ReservationError::TransitionFailed(format!(
                    "Reflection run is not active: {run_id}"
                )));
            }
            let state = ReflectionParkFile::new(&self.identity.paths.reflection).read()?;
            write_optional_run(&self.active_path, None)?;
            Ok(CompletionWithPark {
                outcome,
                launch: None,
                park: ReflectionParkTransition {
                    parked: state.parked_at.is_some(),
                    just_parked: false,
                    state,
                },
            })
        })
    }

    /// No worker took ownership. Leave the journal and pending request for a healthy launcher
    /// (omo #16886). Only the exact reservation generation that failed is released.
    pub fn release_failed_launch(&self, run: &ReservedRun) -> Result<(), ReservationError> {
        self.locked(Some(&run.run_id), None, || {
            // A late rejection may refer to a prior generation of the same legacy run ID.
            if let Some(active) = read_run(&self.active_path)?
                && active.run_id == run.run_id
                && active.reserved_at == run.reserved_at
                && active.launcher_pid == run.launcher_pid
                && active.launcher_hostname == run.launcher_hostname
                && active.launcher_machine_id == run.launcher_machine_id
                && active.launcher_process_start == run.launcher_process_start
            {
                write_optional_run(&self.active_path, None)?;
            }
            Ok(())
        })
    }

    /// Promotes a lone `pending.json` (no `active.lock`) under THIS process as launcher. Only a
    /// release without promotion leaves that state (omo #12517, DESIGN.r2 4.1b); session reconcile
    /// calls this first. `wait_timeout_ms` of zero reports contention without blocking.
    pub fn promote_pending(
        &self,
        wait_timeout_ms: Option<u64>,
    ) -> Result<Option<ReservedRun>, ReservationError> {
        self.locked_with_wait(None, wait_timeout_ms, None, || {
            let current = self.read_state_unlocked()?;
            let Some(pending) = &current.pending else {
                return Ok(None);
            };
            if current.active.is_some() {
                return Ok(None);
            }
            let mut snapshots = BTreeMap::new();
            for id in &pending.request.conversation_ids {
                let journal = (self.get_journal)(id)?;
                let state = journal
                    .get_state()
                    .map_err(|e| ReservationError::Journal(e.to_string()))?;
                snapshots.insert(
                    id.clone(),
                    JournalSnapshot {
                        conversation_id: id.clone(),
                        state,
                        snapshot: None,
                    },
                );
            }
            let (state, launch) = promote_transition(current, &snapshots, &self.config);
            if let Some(run) = &launch {
                let park_file = ReflectionParkFile::new(&self.identity.paths.reflection);
                let park = park_file.read()?;
                let now = (self.now_iso)();
                match gate_reflection_request(&park, &run.request, &now)
                    .map_err(|error| ReservationError::CorruptState(error.to_string()))?
                {
                    ReflectionParkGate::Parked { .. } => {
                        self.write_state_unlocked(&ReservationState::default())?;
                        return Ok(None);
                    }
                    ReflectionParkGate::Probe => {
                        park_file.write(&mark_reflection_probe(&park, &now))?;
                    }
                    ReflectionParkGate::Open => {}
                }
            }
            let promoted = launch.map(|mut run| {
                self.stamp_launch_owner(&mut run);
                run
            });
            let next_state = match &promoted {
                Some(run) => ReservationState {
                    active: Some(run.clone()),
                    pending: None,
                },
                None => state,
            };
            self.write_state_unlocked(&next_state)?;
            Ok(promoted)
        })
    }

    /// Moves `pending.json` aside as `pending.json.stale-<time>` (bytes unchanged) when `is_stale` decides the
    /// queued run must never launch late (omo #15917): nothing promotes it afterwards, and its run id stays
    /// minted. `is_stale` sees the state and when `pending.json` was last written (epoch millis), under the
    /// scheduler lock. Returns the run set aside. `wait_timeout_ms` of zero reports contention without blocking.
    pub fn set_aside_pending(
        &self,
        is_stale: &dyn Fn(&ReservationState, Option<i64>) -> bool,
        wait_timeout_ms: Option<u64>,
    ) -> Result<Option<ReservedRun>, ReservationError> {
        self.locked_with_wait(None, wait_timeout_ms, None, || {
            let state = self.read_state_unlocked()?;
            let Some(pending) = state.pending.clone() else {
                return Ok(None);
            };
            let written_at = std::fs::metadata(&self.pending_path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok());
            if !is_stale(&state, written_at) {
                return Ok(None);
            }
            let reflection_dir = &self.identity.paths.reflection;
            let run_number = reflection_run_number(&pending.run_id);
            if run_number > 0 {
                record_reflection_run_id_mark(reflection_dir, run_number)?;
            }
            let bytes = std::fs::read_to_string(&self.pending_path)?;
            let at = parse_rfc3339(&(self.now_iso)()).unwrap_or_else(now_millis);
            let moved =
                move_reservation_file_aside(reflection_dir, "pending.json", "stale", &bytes, at)?;
            Ok(moved.map(|_| pending))
        })
    }

    /// Reads the current reservation state from disk under lock.
    pub fn read_state(&self) -> Result<ReservationState, ReservationError> {
        self.read_state_with_wait(None)
    }

    pub fn read_park(
        &self,
        wait_timeout_ms: Option<u64>,
    ) -> Result<ReflectionParkState, ReservationError> {
        self.locked_with_wait(None, wait_timeout_ms, None, || {
            ReflectionParkFile::new(&self.identity.paths.reflection)
                .read()
                .map_err(ReservationError::Io)
        })
    }

    /// Reads with an explicit scheduler wait; zero reports contention without blocking.
    pub fn read_state_with_wait(
        &self,
        wait_timeout_ms: Option<u64>,
    ) -> Result<ReservationState, ReservationError> {
        self.locked_with_wait(None, wait_timeout_ms, None, || self.read_state_unlocked())
    }

    fn stamp_launch_owner(&self, run: &mut ReservedRun) {
        let launcher = (self.launcher_identity)();
        run.reserved_at = Some((self.now_iso)());
        run.launcher_pid = Some(launcher.pid);
        run.launcher_machine_id = launcher.machine_id;
        run.launcher_hostname = Some(launcher.hostname);
        run.launcher_process_start = launcher.process_start;
    }

    fn locked<T, F>(
        &self,
        run_id: Option<&str>,
        cancellation: Option<&dyn Fn() -> bool>,
        task: F,
    ) -> Result<T, ReservationError>
    where
        F: FnOnce() -> Result<T, ReservationError>,
    {
        self.locked_with_wait(run_id, None, cancellation, task)
    }

    fn locked_with_wait<T, F>(
        &self,
        run_id: Option<&str>,
        wait_timeout_ms: Option<u64>,
        cancellation: Option<&dyn Fn() -> bool>,
        task: F,
    ) -> Result<T, ReservationError>
    where
        F: FnOnce() -> Result<T, ReservationError>,
    {
        throw_if_aborted(cancellation)?;
        let record = create_lock_record(
            "reflection-scheduler",
            CreateLockRecordOptions {
                run_id: run_id.map(String::from),
            },
        )
        .map_err(|e| ReservationError::Lock(e.to_string()))?;
        throw_if_aborted(cancellation)?;

        let acquire_options = AcquireLockOptions {
            wait_timeout_ms: Some(wait_timeout_ms.unwrap_or(5_000)),
            cancellation,
            ..Default::default()
        };

        with_lock(&self.scheduler_lock_path, &record, &acquire_options, task).map_err(|err| {
            match err {
                WithLockError::Acquire(AcquireLockError::Aborted) => ReservationError::Aborted,
                WithLockError::Acquire(AcquireLockError::Contention(error)) => {
                    ReservationError::Contention(error)
                }
                WithLockError::Acquire(e) => ReservationError::Lock(e.to_string()),
                WithLockError::User(e) => e,
            }
        })
    }

    fn read_state_unlocked(&self) -> Result<ReservationState, ReservationError> {
        sweep_park_temporaries(&self.identity.paths.reflection)?;
        let active = read_run(&self.active_path)?;
        let pending = read_run(&self.pending_path)?;

        let pending = match (active.as_ref(), pending) {
            (Some(a), Some(p)) if a.run_id == p.run_id => None,
            (_, p) => p,
        };

        Ok(ReservationState { active, pending })
    }

    fn write_state_unlocked(&self, state: &ReservationState) -> Result<(), ReservationError> {
        std::fs::create_dir_all(&self.identity.paths.reflection)?;
        write_optional_run(&self.active_path, state.active.as_ref())?;
        write_optional_run(&self.pending_path, state.pending.as_ref())?;
        Ok(())
    }
}

fn sweep_park_temporaries(reflection_dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(reflection_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let prefix = format!("{PARK_FILENAME}.tmp-");
    for entry in entries {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if file_type.is_file() {
            unlink_if_present(&entry.path())?;
        }
    }
    Ok(())
}

/// Pinned `signal?.throwIfAborted()`: a cancellation probe that reports aborted becomes an error.
fn throw_if_aborted(cancellation: Option<&dyn Fn() -> bool>) -> Result<(), ReservationError> {
    if cancellation.map(|probe| probe()).unwrap_or(false) {
        return Err(ReservationError::Aborted);
    }
    Ok(())
}

/// Dream bookkeeping persisted after a completed dream run (`reflection/reservation.ts:107`).
#[derive(Debug, Serialize)]
struct DreamState<'a> {
    last_dream_at: &'a str,
    #[serde(rename = "lastRunId")]
    last_run_id: &'a str,
}

fn write_dream_state(runtime: &Path, now_iso: &str, run_id: &str) -> Result<(), ReservationError> {
    let state = DreamState {
        last_dream_at: now_iso,
        last_run_id: run_id,
    };
    write_json_atomic(&runtime.join("dream").join("state.json"), &state)
        .map_err(ReservationError::Io)
}

pub(crate) fn read_run(path: &Path) -> Result<Option<ReservedRun>, ReservationError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReservationError::Io(e)),
    };
    let parsed: ReservedRun = serde_json::from_str(&raw).map_err(|e| {
        ReservationError::CorruptState(format!(
            "Invalid reflection reservation {}: {e}",
            path.display()
        ))
    })?;
    Ok(Some(parsed))
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_name = format!(
        "{}.tmp-{}",
        path.file_name().and_then(|f| f.to_str()).unwrap_or("run"),
        crate::support::random::random_id()
    );
    let temp_path = path.with_file_name(temp_name);
    let mut file = std::fs::File::create(&temp_path)?;
    serde_json::to_writer_pretty(&mut file, value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    use std::io::Write;
    file.write_all(b"\n")?;
    file.sync_all()?;
    std::fs::rename(temp_path, path)
}

fn write_optional_run(path: &Path, run: Option<&ReservedRun>) -> std::io::Result<()> {
    match run {
        Some(r) => write_json_atomic(path, r),
        None => {
            if let Err(e) = std::fs::remove_file(path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e);
            }
            Ok(())
        }
    }
}

/// Moves a torn `active.lock` aside as `active.lock.torn-<time>` (omo #11976 case E); see
/// [`move_reservation_file_aside`].
pub fn move_torn_reservation_aside(
    reflection_dir: &Path,
    expected: &str,
    at_millis: i64,
) -> std::io::Result<Option<String>> {
    move_reservation_file_aside(reflection_dir, "active.lock", "torn", expected, at_millis)
}

/// Moves a reservation file aside as `<file>.<label>-<time>`, bytes unchanged, never deleting it: a torn
/// `active.lock` (omo #11976 case E, label `torn`) or a `pending.json` queued behind a stale holder (omo
/// #15917, label `stale`). The caller holds the scheduler lock and has decided the file must never run.
/// Returns the new name, or `None` when the file is gone or no longer the bytes the caller decided on.
pub fn move_reservation_file_aside(
    reflection_dir: &Path,
    file: &str,
    label: &str,
    expected: &str,
    at_millis: i64,
) -> std::io::Result<Option<String>> {
    let path = reflection_dir.join(file);
    let current = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if current != expected {
        return Ok(None);
    }
    let stamp = format_rfc3339_millis(at_millis).replace([':', '.'], "-");
    let name = format!("{file}.{label}-{stamp}");
    std::fs::rename(&path, reflection_dir.join(&name))?;
    Ok(Some(name))
}

/// Whether `value` has the shape of a persisted reservation (`isReservedRun`).
pub fn is_reserved_run(value: &serde_json::Value) -> bool {
    let Some(run) = value.as_object() else {
        return false;
    };
    let named = run
        .get("runId")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|run_id| !run_id.is_empty());
    named && run.get("request").is_some_and(is_reflection_request)
}

fn is_reflection_request(value: &serde_json::Value) -> bool {
    let Some(request) = value.as_object() else {
        return false;
    };
    let trigger = request.get("trigger").and_then(serde_json::Value::as_str);
    let origin = request.get("origin");
    let trigger_ok = matches!(
        trigger,
        Some("manual" | "compaction" | "step-count" | "dream")
    );
    let origin_ok = if trigger == Some("dream") {
        matches!(
            origin.and_then(serde_json::Value::as_str),
            Some("manual" | "idle" | "shutdown" | "pressure")
        )
    } else {
        origin.is_none()
    };
    let conversations_ok = request
        .get("conversationIds")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|ids| ids.iter().all(serde_json::Value::is_string));
    let snapshots_ok = request
        .get("snapshots")
        .is_some_and(serde_json::Value::is_array);
    let target_ok = match request.get("targetDoc") {
        None => true,
        Some(target) => trigger == Some("dream") && target.is_string(),
    };
    trigger_ok && origin_ok && conversations_ok && snapshots_ok && target_ok
}

fn default_launcher_identity() -> ReflectionLauncherIdentity {
    let pid = std::process::id();
    ReflectionLauncherIdentity {
        pid,
        hostname: hostname(),
        machine_id: super::launcher_host::current_launcher_machine_id(),
        process_start: get_process_start_identity(pid),
    }
}

#[cfg(test)]
#[path = "reservation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "reservation_park_tests.rs"]
mod park_tests;
