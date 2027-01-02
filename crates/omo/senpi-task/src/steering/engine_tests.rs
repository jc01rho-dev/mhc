//! Translated from `steering/engine.test.ts` and `steering/engine-one-shot.test.ts`.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use pretty_assertions::assert_eq;

use super::*;
use crate::agents::interaction_policy_for_agent;
use crate::host::HostError;
use crate::lifecycle::{
    DestroyCause, HostSessionCancelPort, HostSessionCancelSink, HostSessionEnd, HostSessionEndVia,
};
use crate::manager::{ManagedChildHandle, ManagedChildListener, Unsubscribe};
use crate::runners::RunnerOutcome;
use crate::state::{
    DeliverAs, PendingSteeringEntry, TaskRecord, TaskRecordInput, TaskStatus, TaskTransition,
    create_task_record,
};
use crate::steering::engine::message_sha256;
use crate::store::{StateDirConfig, TaskRecordDiagnostic, TaskRecordStore};

type Shared<T> = Arc<Mutex<T>>;
type FollowUpGate = Arc<(Mutex<(bool, bool)>, Condvar)>;

fn now_iso() -> String {
    crate::shared::iso_from_ms(chrono::Utc::now().timestamp_millis())
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug)]
enum Flavor {
    InProcess,
    Rpc,
}

const FLAVORS: [Flavor; 2] = [Flavor::InProcess, Flavor::Rpc];

#[derive(Default)]
struct FakeHandle {
    task_id: String,
    pid: Option<i64>,
    abort_rejects: bool,
    steer_calls: Shared<Vec<String>>,
    follow_up_calls: Shared<Vec<String>>,
    abort_calls: Shared<usize>,
    /// Ordered `steer:x` / `followUp:x` log (the TS orderTrackingHandle wrapper).
    order: Shared<Vec<String>>,
    last_text: Shared<Option<String>>,
    follow_up_gate: Option<FollowUpGate>,
    /// The `clientMessageId` each identified input carried (`#2838 step 4`).
    identities: Shared<Vec<String>>,
    liveness: Shared<Option<crate::state::host_liveness::HostLivenessStatus>>,
    /// Refuse every input with `HostSessionUnresponsiveError` (nothing sent).
    unresponsive: Shared<bool>,
    /// Refuse every input with `SessionHeldElsewhereError` (the path is held by another owner).
    held_elsewhere: Shared<bool>,
    /// Refuse a follow-up with a plain host error: the child answered, and said no.
    refuse_follow_up: Shared<bool>,
    /// Mid-drain the child stops answering: entries after the first successful delivery fail.
    stop_after_first_send: Shared<bool>,
    /// Runs inside `follow_up`, before the refusal: a step that lands while the prompt is in flight.
    on_follow_up: Shared<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Refuse a steer as a session without a connection, after this step lands mid-flight.
    detach_on_steer: Shared<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeHandle {
    fn new(task_id: &str, flavor: Flavor) -> Arc<Self> {
        Arc::new(Self::build(task_id, flavor, false))
    }

    fn build(task_id: &str, flavor: Flavor, abort_rejects: bool) -> Self {
        Self {
            task_id: task_id.to_string(),
            pid: matches!(flavor, Flavor::Rpc).then_some(4321),
            abort_rejects,
            ..Self::default()
        }
    }

    fn steers(&self) -> Vec<String> {
        lock(&self.steer_calls).clone()
    }

    fn follow_ups(&self) -> Vec<String> {
        lock(&self.follow_up_calls).clone()
    }

    fn aborts(&self) -> usize {
        *lock(&self.abort_calls)
    }

    fn order(&self) -> Vec<String> {
        lock(&self.order).clone()
    }
}

impl ManagedChildHandle for FakeHandle {
    fn task_id(&self) -> &str {
        &self.task_id
    }
    fn session_id(&self) -> Option<String> {
        Some(format!("sess-{}", self.task_id))
    }
    fn pid(&self) -> Option<i64> {
        self.pid
    }
    fn steer(&self, text: &str) -> Result<(), HostError> {
        let detach = lock(&self.detach_on_steer).clone();
        if let Some(mid_flight) = detach {
            mid_flight();
            return Err(
                crate::runners::rpc_host::session_wire::host_session_detached_error("steer"),
            );
        }
        if *lock(&self.held_elsewhere) {
            return Err(
                crate::runners::rpc_host::session_wire::session_held_elsewhere_error("steer"),
            );
        }
        lock(&self.order).push(format!("steer:{text}"));
        lock(&self.steer_calls).push(text.to_string());
        Ok(())
    }
    fn follow_up(&self, text: &str) -> Result<(), HostError> {
        let mid_flight = lock(&self.on_follow_up).clone();
        if let Some(mid_flight) = mid_flight {
            mid_flight();
        }
        if *lock(&self.refuse_follow_up) {
            return Err(HostError {
                message: "the child refused the revival prompt".to_string(),
            });
        }
        if *lock(&self.held_elsewhere) {
            return Err(
                crate::runners::rpc_host::session_wire::session_held_elsewhere_error("followUp"),
            );
        }
        if *lock(&self.unresponsive) {
            return Err(crate::runners::rpc_host::session_wire::host_session_unresponsive_error());
        }
        if let Some(gate) = &self.follow_up_gate {
            let (state, changed) = &**gate;
            let mut state = lock(state);
            state.0 = true;
            changed.notify_all();
            while !state.1 {
                state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
        lock(&self.order).push(format!("followUp:{text}"));
        lock(&self.follow_up_calls).push(text.to_string());
        Ok(())
    }
    fn abort(&self) -> Result<(), HostError> {
        *lock(&self.abort_calls) += 1;
        if self.abort_rejects {
            return Err(HostError {
                message: "child already exited".to_string(),
            });
        }
        Ok(())
    }
    fn subscribe(&self, _listener: ManagedChildListener) -> Unsubscribe {
        Box::new(|| {})
    }
    fn wait_for_outcome(&self) -> RunnerOutcome {
        RunnerOutcome::Cancelled
    }
    fn last_assistant_text(&self) -> Option<String> {
        lock(&self.last_text).clone()
    }
    fn dispose(&self) -> Result<(), HostError> {
        Ok(())
    }
    fn steer_with_identity(
        &self,
        text: &str,
        identity: &crate::manager::child_handle::InputIdentity,
    ) -> Result<(), HostError> {
        if *lock(&self.unresponsive) {
            return Err(crate::runners::rpc_host::session_wire::host_session_unresponsive_error());
        }
        lock(&self.identities).push(identity.client_message_id.clone());
        self.steer(text)
    }
    fn follow_up_with_identity(
        &self,
        text: &str,
        identity: &crate::manager::child_handle::InputIdentity,
    ) -> Result<(), HostError> {
        if *lock(&self.unresponsive) {
            return Err(crate::runners::rpc_host::session_wire::host_session_unresponsive_error());
        }
        lock(&self.identities).push(identity.client_message_id.clone());
        let delivered = self.follow_up(text);
        if delivered.is_ok() && *lock(&self.stop_after_first_send) {
            *lock(&self.unresponsive) = true;
        }
        delivered
    }
    fn liveness(&self) -> Option<crate::state::host_liveness::HostLivenessStatus> {
        *lock(&self.liveness)
    }
}

#[derive(Default)]
struct FakeDestruction {
    calls: Mutex<Vec<(String, DestroyCause)>>,
    /// Destructions fenced to the handle that was live when they were asked for.
    fenced: Mutex<Vec<(String, DestroyCause)>>,
    host_cancel: Mutex<Option<Arc<dyn HostSessionCancelPort>>>,
}

impl DestructionPort for FakeDestruction {
    fn destroy_resident_task(&self, task_id: &str, cause: DestroyCause) -> Result<(), HostError> {
        lock(&self.calls).push((task_id.to_string(), cause));
        Ok(())
    }
    fn destroy_resident_task_if_current(
        &self,
        task_id: &str,
        cause: DestroyCause,
        _handle: &Arc<dyn ManagedChildHandle>,
    ) -> Result<(), HostError> {
        lock(&self.fenced).push((task_id.to_string(), cause));
        Ok(())
    }
    fn host_session_cancel(&self) -> Option<Arc<dyn HostSessionCancelPort>> {
        lock(&self.host_cancel).clone()
    }
}

/// A lifecycle cancel port whose first end answers `end`; the driver it is handed is kept for the
/// test to finish or settle.
struct ScriptedHostCancel {
    end: HostSessionEnd,
    drivers: Mutex<Vec<Arc<dyn HostSessionCancelSink>>>,
}

impl HostSessionCancelPort for ScriptedHostCancel {
    fn end(&self, _record: &TaskRecord) -> HostSessionEnd {
        self.end
    }
    fn drive(&self, _record: TaskRecord, sink: Arc<dyn HostSessionCancelSink>) {
        lock(&self.drivers).push(sink);
    }
}

type LiveMap = Shared<BTreeMap<String, Arc<dyn ManagedChildHandle>>>;

struct Harness {
    _dir: tempfile::TempDir,
    engine: SteeringEngine,
    store: TaskRecordStore,
    destruction: Arc<FakeDestruction>,
    revive_calls: Shared<Vec<String>>,
    dequeue_calls: Shared<Vec<String>>,
    live: LiveMap,
}

fn port_for(
    store: &TaskRecordStore,
    live: &LiveMap,
    destruction: Arc<FakeDestruction>,
    revive_calls: &Shared<Vec<String>>,
    dequeue_calls: &Shared<Vec<String>>,
    dequeue_result: bool,
) -> SteeringPort {
    let live = Arc::clone(live);
    let revive_calls = Arc::clone(revive_calls);
    let dequeue_calls = Arc::clone(dequeue_calls);
    SteeringPort {
        admit_revival: None,
        send_while_run_held: None,
        is_settling_isolation: None,
        store: store.clone(),
        live_handle: Arc::new(move |task_id| lock(&live).get(task_id).cloned()),
        dequeue_pending: Arc::new(move |task_id| {
            lock(&dequeue_calls).push(task_id.to_string());
            dequeue_result
        }),
        reacquire_for_revive: Arc::new(move |task_id| {
            lock(&revive_calls).push(task_id.to_string())
        }),
        destruction,
        run_stats_snapshot: Arc::new(|_| None),
        stop_requested: None,
        stop_settled: None,
        now: Arc::new(|| 1_783_296_000_000),
    }
}

fn harness_with_dequeue(dequeue_result: bool) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = TaskRecordStore::new(&StateDirConfig {
        project_dir: dir.path().to_path_buf(),
        task_state_dir: None,
    });
    let live: LiveMap = Arc::default();
    let destruction = Arc::new(FakeDestruction::default());
    let revive_calls = Shared::default();
    let dequeue_calls = Shared::default();
    let engine = SteeringEngine::new(port_for(
        &store,
        &live,
        Arc::clone(&destruction),
        &revive_calls,
        &dequeue_calls,
        dequeue_result,
    ));
    Harness {
        _dir: dir,
        engine,
        store,
        destruction,
        revive_calls,
        dequeue_calls,
        live,
    }
}

fn harness() -> Harness {
    harness_with_dequeue(false)
}

impl Harness {
    fn seed(&self, overrides: impl FnOnce(&mut TaskRecordInput)) -> TaskRecord {
        let mut input = TaskRecordInput {
            parent_session_id: "parent-1".to_string(),
            root_session_id: "parent-1".to_string(),
            depth: 1,
            execution_mode: "in-process".to_string(),
            model: "anthropic/claude".to_string(),
            notify_on_terminal: false,
            ..TaskRecordInput::default()
        };
        overrides(&mut input);
        let record = create_task_record(input, None).expect("record");
        self.store.save(&record).expect("save");
        record
    }

    fn seed_record(&self) -> TaskRecord {
        self.seed(|_| {})
    }

    fn set_live(&self, task_id: &str, handle: Arc<dyn ManagedChildHandle>) {
        lock(&self.live).insert(task_id.to_string(), handle);
    }

    fn load(&self, task_id: &str) -> TaskRecord {
        self.store.load(task_id).expect("load").expect("record")
    }

    fn destroy_calls(&self) -> Vec<(String, DestroyCause)> {
        lock(&self.destruction.calls).clone()
    }

    fn transition(&self, task_id: &str, transition: TaskTransition) {
        self.store
            .transition(task_id, &transition)
            .expect("transition");
    }

    fn to_running(&self, record: &TaskRecord) {
        self.transition(
            &record.task_id,
            TaskTransition::Start {
                timestamp: now_iso(),
                pid: None,
                child_session_id: None,
            },
        );
    }

    fn to_completed(&self, record: &TaskRecord) {
        self.to_running(record);
        self.transition(
            &record.task_id,
            TaskTransition::Complete {
                timestamp: now_iso(),
                final_response: "first pass".to_string(),
                run_stats: None,
            },
        );
    }

    /// A fresh store + engine over the SAME state dir (simulated process restart).
    fn restart(&self) -> Harness {
        let store = TaskRecordStore::new(&StateDirConfig {
            project_dir: std::path::PathBuf::new(),
            task_state_dir: Some(self.store.state_dir().to_path_buf()),
        });
        let live: LiveMap = Arc::default();
        let destruction = Arc::new(FakeDestruction::default());
        let revive_calls = Shared::default();
        let dequeue_calls = Shared::default();
        let engine = SteeringEngine::new(port_for(
            &store,
            &live,
            Arc::clone(&destruction),
            &revive_calls,
            &dequeue_calls,
            false,
        ));
        Harness {
            _dir: tempfile::tempdir().expect("tempdir"),
            engine,
            store,
            destruction,
            revive_calls,
            dequeue_calls,
            live,
        }
    }
}

fn send(harness: &Harness, input: SendInput) -> SendOutcome {
    harness.engine.send_to_task(&input).expect("send")
}

fn steer_input(id: &str, message: &str) -> SendInput {
    SendInput {
        deliver_as: Some(DeliverAs::Steer),
        ..SendInput::new(id, message)
    }
}

fn cancel(harness: &Harness, id: &str, reason: Option<&str>) -> CancelOutcome {
    harness
        .engine
        .cancel_task(id, reason, CancelOptions::default())
        .expect("cancel")
}

fn pending_len(record: &TaskRecord) -> usize {
    record.pending_steering.as_ref().map_or(0, Vec::len)
}

#[test]
fn running_resident_child_steer_lands_mid_run_on_the_live_handle() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        let fake = FakeHandle::new(&record.task_id, flavor);
        h.set_live(&record.task_id, fake.clone());
        let outcome = send(&h, steer_input(&record.task_id, "keep going"));
        let SendOutcome::Steered { delivered, .. } = outcome else {
            panic!("expected steered, got {outcome:?}");
        };
        assert_eq!(delivered, DeliverAs::Steer);
        assert_eq!(fake.steers(), vec!["keep going"]);
    }
}

#[test]
fn concurrent_send_to_same_task_is_serialized_without_overwriting_record() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fresh_marker = "fresh concurrent metadata".to_string();
    h.store
        .mutate(&record.task_id, |fresh| TaskRecord {
            description: Some(fresh_marker.clone()),
            ..fresh.clone()
        })
        .expect("fresh mutation");
    let follow_up_gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let mut gated = FakeHandle::build(&record.task_id, Flavor::InProcess, false);
    gated.follow_up_gate = Some(follow_up_gate.clone());
    let fake = Arc::new(gated);
    h.set_live(&record.task_id, fake.clone());
    std::thread::scope(|scope| {
        let engine = &h.engine;
        let id = record.task_id.clone();
        let first = scope.spawn(move || engine.send_to_task(&SendInput::new(id, "first")));
        let (state, changed) = &*follow_up_gate;
        let mut state = lock(state);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !state.0 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, timeout) = changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if timeout.timed_out() {
                break;
            }
        }
        let entered = state.0;
        drop(state);
        let second = entered.then(|| {
            h.engine
                .send_to_task(&SendInput::new(&record.task_id, "second"))
        });
        {
            let (state, changed) = &*follow_up_gate;
            lock(state).1 = true;
            changed.notify_all();
        }
        assert!(entered, "follow_up was not entered in time");
        let second = second.expect("second send result").expect("send");
        assert!(
            matches!(second, SendOutcome::NotContinuable { .. }),
            "{second:?}"
        );
        assert!(matches!(
            first.join().expect("first send").expect("send"),
            SendOutcome::Revived { .. }
        ));
    });
    assert_eq!(
        h.load(&record.task_id).description.as_deref(),
        Some(fresh_marker.as_str())
    );
}

#[test]
fn completed_resident_child_revives_on_the_same_instance_with_incremented_epoch() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_completed(&record);
        let fake = FakeHandle::new(&record.task_id, flavor);
        h.set_live(&record.task_id, fake.clone());
        let outcome = send(&h, SendInput::new(&record.task_id, "second pass"));
        let SendOutcome::Revived { run_epoch, .. } = outcome else {
            panic!("expected revived, got {outcome:?}");
        };
        assert_eq!(run_epoch, 1);
        assert_eq!(fake.follow_ups(), vec!["second pass"]);
        let revived = h.load(&record.task_id);
        assert_eq!(revived.status, TaskStatus::Running);
        assert_eq!(
            revived.residency_state,
            crate::state::ResidencyState::Resident
        );
        assert_eq!(revived.notification.run_epoch, 1);
        assert!(lock(&h.revive_calls).contains(&record.task_id));
    }
}

/// #12077: a refused warm revival prompt restores the finished run instead of stranding the record
/// as `running` with nothing tracking it, and the epoch the refusal issued is burnt.
#[test]
fn a_refused_warm_revival_restores_the_finished_run_and_burns_its_epoch() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_completed(&record);
        let fake = FakeHandle::new(&record.task_id, flavor);
        *lock(&fake.refuse_follow_up) = true;
        h.set_live(&record.task_id, fake.clone());

        let refused = h
            .engine
            .send_to_task(&SendInput::new(&record.task_id, "second pass"));

        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(fake.follow_ups(), Vec::<String>::new());
        let restored = h.load(&record.task_id);
        assert_eq!(restored.status, TaskStatus::Completed);
        assert_eq!(
            restored.residency_state,
            crate::state::ResidencyState::Resident
        );
        assert_eq!(restored.final_response.as_deref(), Some("first pass"));
        assert_eq!(restored.notification.run_epoch, 0);
        // The undone epoch was issued, so every later run starts above it.
        assert_eq!(restored.burnt_epoch, Some(1.0));
        assert_eq!(
            restored.updated_at,
            crate::shared::iso_from_ms(1_783_296_000_000),
            "the restore stamps the refused revival's own time"
        );
        let event_lines: Vec<serde_json::Value> = std::fs::read_to_string(
            h.store
                .state_dir()
                .join("logs")
                .join(format!("{}.jsonl", record.task_id)),
        )
        .expect("event log")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
        let refused_event = event_lines
            .iter()
            .find(|event| event["type"] == "revived_refused")
            .expect("revived_refused event after the restore lands");
        assert_eq!(refused_event["payload"]["run_epoch"], 1);
        assert!(lock(&h.revive_calls).is_empty());
        // The strand this fixes: a later send no longer steers a child nobody tracks; it is a revive.
        *lock(&fake.refuse_follow_up) = false;
        let retried = send(&h, SendInput::new(&record.task_id, "second pass"));
        let SendOutcome::Revived { run_epoch, .. } = retried else {
            panic!("expected revived, got {retried:?}");
        };
        assert_eq!(run_epoch, 2);
        assert_eq!(h.load(&record.task_id).status, TaskStatus::Running);
    }
}

/// #12077: a host session that stops answering mid-prompt may have taken it, so the delivery is
/// uncertain and the revived run stays: it is never put back as a finished run the child may be
/// running again, and no later send replays the same message implicitly.
#[test]
fn an_unresponsive_warm_revival_prompt_keeps_the_revived_run() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.unresponsive) = true;
    h.set_live(&record.task_id, fake.clone());

    let outcome = h
        .engine
        .send_to_task(&SendInput::new(&record.task_id, "second pass"))
        .expect("uncertain outcome");

    assert!(
        matches!(&outcome, SendOutcome::Uncertain { run_epoch: 1, .. }),
        "{outcome:?}"
    );
    let mut revived = h.load(&record.task_id);
    assert_eq!(revived.status, TaskStatus::Running);
    assert_eq!(revived.notification.run_epoch, 1);
    assert_eq!(revived.burnt_epoch, None);
    let marker = revived
        .revive_delivery_uncertain
        .expect("uncertainty marker");
    assert_eq!(marker.run_epoch, 1.0);
    assert_eq!(marker.message_sha256, message_sha256("second pass"));
    // The same message must not be replayed implicitly.
    let again = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(
        matches!(again, SendOutcome::Uncertain { run_epoch: 1, .. }),
        "{again:?}"
    );
    assert_eq!(fake.follow_ups(), Vec::<String>::new());
    // A distinct message is not a replay. While the session still refuses input it queues, and the
    // queue is delivered to the live child once the session answers again.
    let queued = send(&h, SendInput::new(&record.task_id, "a queued note"));
    assert!(
        matches!(
            queued,
            SendOutcome::Queued {
                queue_position: 1,
                ..
            }
        ),
        "{queued:?}"
    );
    assert_eq!(fake.follow_ups(), Vec::<String>::new());
    *lock(&fake.unresponsive) = false;
    h.engine
        .notify_started(&record.task_id)
        .expect("drain on recovery");
    assert_eq!(fake.follow_ups(), vec!["a queued note".to_string()]);
    assert_eq!(h.load(&record.task_id).pending_steering, None);
    // Once the session answers, a distinct message goes straight to the live child instead of
    // queueing behind an owed batch nothing would ever drain.
    let live = send(&h, SendInput::new(&record.task_id, "a live note"));
    assert!(
        matches!(
            live,
            SendOutcome::Steered {
                delivered: DeliverAs::FollowUp,
                ..
            }
        ),
        "{live:?}"
    );
    assert_eq!(
        fake.follow_ups(),
        vec!["a queued note".to_string(), "a live note".to_string()]
    );
    assert_eq!(h.load(&record.task_id).pending_steering, None);
    // Only the revival prompt's own acknowledgment resolves the marker; delivering other messages
    // proves nothing about it, so the marker survives them and the owed message stays fenced.
    revived = h.load(&record.task_id);
    assert_eq!(revived.revive_delivery_uncertain, Some(marker));
    let owed_again = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(
        matches!(owed_again, SendOutcome::Uncertain { run_epoch: 1, .. }),
        "{owed_again:?}"
    );
}

/// A stop or cancel that ends the revived run while its prompt is in flight leaves no run to fence,
/// but the prompt may have reached the child: the send still answers Uncertain, never a store error.
#[test]
fn an_unconfirmed_revival_prompt_on_a_run_that_just_ended_still_answers_uncertain() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.unresponsive) = true;
    let store = h.store.clone();
    let task_id = record.task_id.clone();
    let cancelled_in_flight = task_id.clone();
    let cancel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        store
            .transition(
                &cancelled_in_flight,
                &TaskTransition::Cancel {
                    timestamp: now_iso(),
                    error_message: None,
                    run_stats: None,
                },
            )
            .expect("cancel lands while the prompt is in flight");
    });
    *lock(&fake.on_follow_up) = Some(cancel);
    h.set_live(&task_id, fake.clone());

    let outcome = h
        .engine
        .send_to_task(&SendInput::new(&task_id, "second pass"))
        .expect("uncertain outcome");

    assert!(
        matches!(&outcome, SendOutcome::Uncertain { run_epoch: 1, .. }),
        "{outcome:?}"
    );
    let ended = h.load(&task_id);
    assert_eq!(ended.status, TaskStatus::Cancelled);
    assert_eq!(ended.revive_delivery_uncertain, None);
}

/// A queued batch that drains only its first entries (the session stops answering mid-drain)
/// must not clear the marker of an owed entry that never reached the child: it stays queued
/// and keeps fencing its resend.
#[test]
fn a_mid_drain_outage_keeps_the_marker_of_the_undrained_owed_entry() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let mut running = h.load(&record.task_id);
    running.pending_steering = Some(vec![
        PendingSteeringEntry {
            id: "ps-1".into(),
            message: "a different note".into(),
            deliver_as: DeliverAs::FollowUp,
            workpool: None,
        },
        PendingSteeringEntry {
            id: "ps-2".into(),
            message: "second pass".into(),
            deliver_as: DeliverAs::FollowUp,
            workpool: None,
        },
    ]);
    running.revive_delivery_uncertain = Some(crate::state::ReviveDeliveryUncertainty {
        run_epoch: running.notification.run_epoch as f64,
        message_sha256: message_sha256("second pass"),
    });
    h.store.replace(&running).expect("seeded queue");
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.stop_after_first_send) = true;
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("drain");

    assert_eq!(fake.follow_ups(), vec!["a different note".to_string()]);
    let after = h.load(&record.task_id);
    let remaining = after.pending_steering.expect("owed entry stays queued");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, "ps-2");
    assert_eq!(
        after
            .revive_delivery_uncertain
            .as_ref()
            .map(|m| m.message_sha256.as_str()),
        Some(message_sha256("second pass").as_str())
    );
    // The owed message is still fenced: resending it answers Uncertain, never a replay.
    let owed = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(matches!(owed, SendOutcome::Uncertain { .. }), "{owed:?}");
}

/// #12077: a stale marker from an ended epoch never blocks a fresh revival: completing the run
/// and reviving with a new message replaces the marker instead of replaying the owed prompt.
#[test]
fn a_stale_marker_from_a_prior_epoch_does_not_block_a_new_revival() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.unresponsive) = true;
    h.set_live(&record.task_id, fake.clone());
    let outcome = h
        .engine
        .send_to_task(&SendInput::new(&record.task_id, "second pass"))
        .expect("uncertain outcome");
    assert!(
        matches!(&outcome, SendOutcome::Uncertain { run_epoch: 1, .. }),
        "{outcome:?}"
    );
    // The run ends; the marker now fences an epoch that is over.
    h.transition(
        &record.task_id,
        TaskTransition::Complete {
            timestamp: now_iso(),
            final_response: "done".into(),
            run_stats: None,
        },
    );
    *lock(&fake.unresponsive) = false;
    let revived = send(&h, SendInput::new(&record.task_id, "third pass"));
    assert!(
        matches!(revived, SendOutcome::Revived { run_epoch: 2, .. }),
        "{revived:?}"
    );
    let loaded = h.load(&record.task_id);
    assert_eq!(loaded.notification.run_epoch, 2);
    assert_eq!(loaded.revive_delivery_uncertain, None);
}

/// #12077: a pending record with a leftover marker still fences the owed message itself, while
/// a distinct message takes the ordinary pending path and queues without touching the marker.
#[test]
fn a_marker_on_a_pending_record_fences_only_the_owed_message() {
    let h = harness();
    let record = h.seed_record();
    h.transition(
        &record.task_id,
        TaskTransition::Start {
            timestamp: now_iso(),
            pid: None,
            child_session_id: None,
        },
    );
    let mut running = h.load(&record.task_id);
    running.status = TaskStatus::Pending;
    running.revive_delivery_uncertain = Some(crate::state::ReviveDeliveryUncertainty {
        run_epoch: running.notification.run_epoch as f64,
        message_sha256: message_sha256("second pass"),
    });
    h.store.replace(&running).expect("replace");
    // The owed message itself is still fenced: resending it answers Uncertain, never a replay.
    let owed = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(
        matches!(owed, SendOutcome::Uncertain { run_epoch: 0, .. }),
        "{owed:?}"
    );
    // A distinct message queues on the ordinary pending path.
    let outcome = send(&h, SendInput::new(&record.task_id, "a different note"));
    assert!(
        matches!(
            outcome,
            SendOutcome::Queued {
                queue_position: 1,
                ..
            }
        ),
        "{outcome:?}"
    );
    let loaded = h.load(&record.task_id);
    assert_eq!(
        loaded.pending_steering.as_deref().map(|q| q.len()),
        Some(1),
        "only the distinct note queued"
    );
    assert!(
        loaded.revive_delivery_uncertain.is_some(),
        "the owed marker is untouched by a distinct queue entry"
    );
}

/// #12077: a marker left on a terminal record keeps fencing only its own message: the owed
/// message answers Uncertain even after the run ended, while a distinct message revives the
/// task into a new epoch whose `build_revived` replaces the stale marker instead of replaying it.
#[test]
fn a_terminal_marker_fences_its_message_and_a_distinct_send_revives_past_it() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let mut terminal = h.load(&record.task_id);
    terminal.revive_delivery_uncertain = Some(crate::state::ReviveDeliveryUncertainty {
        run_epoch: terminal.notification.run_epoch as f64,
        message_sha256: message_sha256("second pass"),
    });
    h.store.replace(&terminal).expect("replace");
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    h.set_live(&record.task_id, fake.clone());
    // The owed message itself cannot be replayed against the dead run.
    let owed = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(matches!(owed, SendOutcome::Uncertain { .. }), "{owed:?}");
    assert_eq!(fake.follow_ups(), Vec::<String>::new());
    // A distinct message revives into the next epoch; build_revived drops the dead-run marker.
    let revived = send(&h, SendInput::new(&record.task_id, "third pass"));
    assert!(
        matches!(revived, SendOutcome::Revived { run_epoch: 1, .. }),
        "{revived:?}"
    );
    let loaded = h.load(&record.task_id);
    assert_eq!(loaded.notification.run_epoch, 1);
    assert_eq!(loaded.revive_delivery_uncertain, None);
    assert_eq!(fake.follow_ups(), vec!["third pass".to_string()]);
}

/// #12077: a paused record with a leftover marker fences only its own message: the owed message
/// answers Uncertain, while a distinct message reaches the paused hold path instead of being
/// refused by the marker.
#[test]
fn a_marker_on_a_paused_record_fences_only_the_owed_message() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.transition(
        &record.task_id,
        TaskTransition::Pause {
            timestamp: now_iso(),
        },
    );
    let mut paused = h.load(&record.task_id);
    paused.revive_delivery_uncertain = Some(crate::state::ReviveDeliveryUncertainty {
        run_epoch: paused.notification.run_epoch as f64,
        message_sha256: message_sha256("second pass"),
    });
    h.store.replace(&paused).expect("replace");
    let owed = send(&h, SendInput::new(&record.task_id, "second pass"));
    assert!(matches!(owed, SendOutcome::Uncertain { .. }), "{owed:?}");
    // A distinct message is not fenced: with a held-send port it reaches the paused hold, and the
    // marker (which fences only the owed payload) survives the held delivery.
    let held_port = {
        let mut port = port_for(
            &h.store,
            &h.live,
            Arc::clone(&h.destruction),
            &h.revive_calls,
            &h.dequeue_calls,
            false,
        );
        port.send_while_run_held = Some(Arc::new(|record, message| {
            Some(Ok(SendOutcome::Held {
                task_id: record.task_id.clone(),
                pause_seq: 1,
                entry_id: format!("held:{message}"),
            }))
        }));
        port
    };
    let held_engine = SteeringEngine::new(held_port);
    let distinct = held_engine
        .send_to_task(&SendInput::new(&record.task_id, "a different note"))
        .expect("held send");
    assert!(
        matches!(distinct, SendOutcome::Held { pause_seq: 1, .. }),
        "{distinct:?}"
    );
    let loaded = h.load(&record.task_id);
    assert_eq!(loaded.status, TaskStatus::Paused);
    assert!(loaded.revive_delivery_uncertain.is_some());
}

/// #12077: a stop accepted while the refused prompt was in flight owns the run's ending: the
/// restore leaves that run alone, so it still ends cancelled instead of back at the finished status.
#[test]
fn a_refused_warm_revival_never_takes_back_a_run_whose_stop_was_accepted() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    *lock(&fake.refuse_follow_up) = true;
    // The accepted stop lands while the revival prompt is in flight, as a deferred cancel does.
    let store = h.store.clone();
    let task_id = record.task_id.clone();
    let stopped_in_flight = task_id.clone();
    let stop: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        store
            .mutate(&stopped_in_flight, |fresh| TaskRecord {
                cancel_requested: Some(crate::state::CancelRequest {
                    requested_at: now_iso(),
                    reason: None,
                }),
                ..fresh.clone()
            })
            .expect("accepted stop");
    });
    *lock(&fake.on_follow_up) = Some(stop);
    h.set_live(&record.task_id, fake.clone());

    let refused = h
        .engine
        .send_to_task(&SendInput::new(&task_id, "second pass"));

    assert!(refused.is_err(), "{refused:?}");
    let after = h.load(&task_id);
    assert_eq!(after.status, TaskStatus::Running);
    assert!(after.cancel_requested.is_some());
    assert_eq!(after.notification.run_epoch, 1);
    // The ending belongs to the stop: the engine's own cancel finishes it, never back to completed,
    // and nothing may revive the run meanwhile.
    let nobody_revives = h
        .engine
        .send_to_task(&SendInput::new(&task_id, "too late"))
        .expect("send");
    assert!(
        matches!(nobody_revives, SendOutcome::NotContinuable { .. }),
        "{nobody_revives:?}"
    );
    let ended = h
        .engine
        .cancel_task(&task_id, None, CancelOptions::default())
        .expect("cancel");
    assert!(
        matches!(ended, CancelOutcome::Cancelled { .. }),
        "{ended:?}"
    );
    assert_eq!(h.load(&task_id).status, TaskStatus::Cancelled);
    assert_eq!(h.load(&task_id).burnt_epoch, None);
}

#[test]
fn send_from_an_earlier_epoch_is_stale_and_not_delivered() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let _ = send(&h, SendInput::new(&record.task_id, "advance epoch"));
    let outcome = send(
        &h,
        SendInput {
            expected_run_epoch: Some(0),
            ..SendInput::new(&record.task_id, "must not land")
        },
    );
    assert!(matches!(outcome, SendOutcome::Stale { run_epoch: 1, .. }));
    assert_eq!(fake.follow_ups(), vec!["advance epoch"]);
}

#[test]
fn a_steer_refused_by_a_detached_session_is_queued_and_the_handle_dropped() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.detach_on_steer) = Some(Arc::new(|| {}));
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, steer_input(&record.task_id, "keep going"));

    assert!(
        matches!(
            outcome,
            SendOutcome::Queued {
                queue_position: 1,
                ..
            }
        ),
        "{outcome:?}"
    );
    let parked = h.load(&record.task_id);
    assert_eq!(pending_len(&parked), 1);
    assert_eq!(
        parked.residency_state,
        crate::state::ResidencyState::RpcDetached
    );
    assert_eq!(
        *lock(&h.destruction.fenced),
        vec![(record.task_id.clone(), DestroyCause::RecoveryDetach)]
    );
    assert!(h.destroy_calls().is_empty());
}

#[test]
fn a_steer_refused_by_a_held_elsewhere_session_is_queued_as_host_draining_and_handle_dropped() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.held_elsewhere) = true;
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, steer_input(&record.task_id, "keep going"));

    assert!(
        matches!(
            outcome,
            SendOutcome::Queued {
                queue_position: 1,
                ..
            }
        ),
        "{outcome:?}"
    );
    let parked = h.load(&record.task_id);
    assert_eq!(pending_len(&parked), 1);
    assert_eq!(
        parked.residency_state,
        crate::state::ResidencyState::RpcDetached
    );
    assert_eq!(
        parked.suspension_reason,
        Some(crate::state::SuspensionReason::HostDraining)
    );
    assert_eq!(
        *lock(&h.destruction.fenced),
        vec![(record.task_id.clone(), DestroyCause::RecoveryDetach)]
    );
    assert!(fake.steers().is_empty());
}

#[test]
fn a_drain_refused_by_a_held_elsewhere_session_parks_and_keeps_the_queue() {
    let h = harness();
    let record = h.seed_record();
    send(&h, steer_input(&record.task_id, "first"));
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.held_elsewhere) = true;
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("notify");

    assert_eq!(pending_len(&h.load(&record.task_id)), 1);
    let parked = h.load(&record.task_id);
    assert_eq!(
        parked.residency_state,
        crate::state::ResidencyState::RpcDetached
    );
    assert_eq!(
        parked.suspension_reason,
        Some(crate::state::SuspensionReason::HostDraining)
    );
    assert_eq!(
        *lock(&h.destruction.fenced),
        vec![(record.task_id.clone(), DestroyCause::RecoveryDetach)]
    );
    assert!(fake.steers().is_empty());

    *lock(&fake.held_elsewhere) = false;
    h.engine.notify_started(&record.task_id).expect("drain");
    assert_eq!(fake.steers(), vec!["first"]);
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

#[test]
fn a_drain_refused_by_a_detached_session_parks_and_keeps_the_queue() {
    let h = harness();
    let record = h.seed_record();
    send(&h, steer_input(&record.task_id, "first"));
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.detach_on_steer) = Some(Arc::new(|| {}));
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("notify");

    let parked = h.load(&record.task_id);
    assert_eq!(pending_len(&parked), 1);
    assert_eq!(
        parked.residency_state,
        crate::state::ResidencyState::RpcDetached
    );
    assert_eq!(
        parked.suspension_reason,
        Some(crate::state::SuspensionReason::DaemonUnavailable)
    );
    assert_eq!(
        *lock(&h.destruction.fenced),
        vec![(record.task_id.clone(), DestroyCause::RecoveryDetach)]
    );
    assert!(fake.steers().is_empty());

    *lock(&fake.detach_on_steer) = None;
    h.engine.notify_started(&record.task_id).expect("drain");
    assert_eq!(fake.steers(), vec!["first"]);
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

#[test]
fn a_refused_drain_does_not_park_the_run_that_replaced_its_own() {
    let h = harness();
    let record = h.seed_record();
    send(&h, steer_input(&record.task_id, "first"));
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    let (store, task_id) = (h.store.clone(), record.task_id.clone());
    *lock(&fake.detach_on_steer) = Some(Arc::new(move || {
        store
            .mutate(&task_id, |fresh| {
                let mut next = fresh.clone();
                next.notification.run_epoch += 1;
                next.run_start_epoch = next.notification.run_epoch;
                next
            })
            .expect("the next run starts");
    }));
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("notify");

    let next_run = h.load(&record.task_id);
    assert_eq!(next_run.notification.run_epoch, 1);
    assert_ne!(
        next_run.residency_state,
        crate::state::ResidencyState::RpcDetached
    );
    assert_eq!(next_run.suspension_reason, None);
    assert_eq!(pending_len(&next_run), 1);
    assert!(lock(&h.destruction.fenced).is_empty());
    assert!(h.destroy_calls().is_empty());
}

/// A reattach or fallback advances the epoch inside one run; only a later run, or an epoch this record
/// never issued, makes the caller's epoch stale.
#[test]
fn a_send_after_a_reattach_is_stale_only_outside_its_run() {
    for (run_start_epoch, expected_run_epoch, delivered) in
        [(0, 0, true), (0, 1, true), (0, 2, false), (1, 0, false)]
    {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        h.store
            .mutate(&record.task_id, |fresh| {
                let mut next = fresh.clone();
                next.notification.run_epoch = 1;
                next.run_start_epoch = run_start_epoch;
                next
            })
            .expect("the epoch advances");
        let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
        h.set_live(&record.task_id, fake.clone());

        let outcome = send(
            &h,
            SendInput {
                expected_run_epoch: Some(expected_run_epoch),
                ..steer_input(&record.task_id, "still yours")
            },
        );

        if delivered {
            assert!(
                matches!(outcome, SendOutcome::Steered { .. }),
                "{outcome:?}"
            );
            assert_eq!(fake.steers(), vec!["still yours"]);
        } else {
            assert!(
                matches!(outcome, SendOutcome::Stale { run_epoch: 1, .. }),
                "{outcome:?}"
            );
            assert!(fake.steers().is_empty());
        }
    }
}

#[test]
fn a_run_send_refused_after_the_epoch_moved_is_queued_once_only_within_its_run() {
    for revived in [false, true] {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
        *lock(&fake.unresponsive) = true;
        let (store, task_id) = (h.store.clone(), record.task_id.clone());
        *lock(&fake.on_follow_up) = Some(Arc::new(move || {
            store
                .mutate(&task_id, |fresh| {
                    let mut next = fresh.clone();
                    next.notification.run_epoch = 1;
                    if revived {
                        next.run_start_epoch = 1;
                    }
                    next
                })
                .expect("the epoch advances");
        }));
        h.set_live(&record.task_id, fake.clone());

        let outcome = send(
            &h,
            SendInput {
                deliver_as: Some(DeliverAs::FollowUp),
                expected_run_epoch: Some(0),
                ..SendInput::new(&record.task_id, "first")
            },
        );
        *lock(&fake.on_follow_up) = None;
        *lock(&fake.unresponsive) = false;
        h.engine.notify_started(&record.task_id).expect("drain");
        h.engine
            .notify_started(&record.task_id)
            .expect("drain again");

        if revived {
            assert!(
                matches!(outcome, SendOutcome::Stale { run_epoch: 1, .. }),
                "{outcome:?}"
            );
            assert!(fake.follow_ups().is_empty());
        } else {
            assert!(
                matches!(
                    outcome,
                    SendOutcome::Queued {
                        queue_position: 1,
                        ..
                    }
                ),
                "{outcome:?}"
            );
            assert_eq!(fake.follow_ups(), vec!["first"]);
        }
        assert_eq!(pending_len(&h.load(&record.task_id)), 0);
    }
}

#[test]
fn a_refused_steer_is_not_parked_on_the_run_that_replaced_its_own() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    let (store, task_id) = (h.store.clone(), record.task_id.clone());
    *lock(&fake.detach_on_steer) = Some(Arc::new(move || {
        store
            .mutate(&task_id, |fresh| {
                let mut next = fresh.clone();
                next.notification.run_epoch += 1;
                next
            })
            .expect("the next run starts");
    }));
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, steer_input(&record.task_id, "for the old run"));

    assert!(
        matches!(outcome, SendOutcome::Stale { run_epoch: 1, .. }),
        "{outcome:?}"
    );
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
    assert!(lock(&h.destruction.fenced).is_empty());
}

#[test]
fn cancel_from_an_earlier_epoch_is_stale_and_does_not_cancel() {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let _ = send(&h, SendInput::new(&record.task_id, "advance epoch"));
    let outcome = h
        .engine
        .cancel_task(
            &record.task_id,
            None,
            CancelOptions {
                expected_run_epoch: Some(0),
                ..CancelOptions::default()
            },
        )
        .expect("cancel");
    assert!(matches!(outcome, CancelOutcome::Stale { run_epoch: 1, .. }));
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Running);
    assert_eq!(fake.aborts(), 0);
}

#[test]
fn interrupt_keeps_partial_text_and_a_later_send_revives() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        let fake = FakeHandle::new(&record.task_id, flavor);
        *lock(&fake.last_text) = Some("partial answer so far".to_string());
        h.set_live(&record.task_id, fake.clone());
        let interrupted = h.engine.interrupt_task(&record.task_id).expect("interrupt");
        let InterruptOutcome::Interrupted {
            previous_status, ..
        } = interrupted
        else {
            panic!("expected interrupted, got {interrupted:?}");
        };
        assert_eq!(previous_status, TaskStatus::Running);
        assert_eq!(fake.aborts(), 1);
        let after = h.load(&record.task_id);
        assert_eq!(after.status, TaskStatus::Interrupted);
        assert_eq!(
            after.final_response.as_deref(),
            Some("partial answer so far")
        );
        let sent = send(&h, SendInput::new(&record.task_id, "resume please"));
        assert!(matches!(sent, SendOutcome::Revived { .. }), "{sent:?}");
        assert_eq!(fake.follow_ups(), vec!["resume please"]);
    }
}

#[test]
fn cancel_runs_destruction_once_and_a_later_send_is_not_continuable() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        let fake = FakeHandle::new(&record.task_id, flavor);
        h.set_live(&record.task_id, fake.clone());
        let cancelled = cancel(&h, &record.task_id, Some("user aborted"));
        let CancelOutcome::Cancelled {
            previous_status, ..
        } = cancelled
        else {
            panic!("expected cancelled, got {cancelled:?}");
        };
        assert_eq!(previous_status, TaskStatus::Running);
        assert_eq!(fake.aborts(), 1);
        assert_eq!(
            h.destroy_calls(),
            vec![(record.task_id.clone(), DestroyCause::Cancel)]
        );
        assert_eq!(h.load(&record.task_id).status, TaskStatus::Cancelled);
        let sent = send(&h, SendInput::new(&record.task_id, "one more"));
        assert!(
            matches!(sent, SendOutcome::NotContinuable { .. }),
            "{sent:?}"
        );
    }
}

#[test]
fn cancel_whose_abort_rejects_still_destroys_exactly_once() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        let fake = Arc::new(FakeHandle::build(&record.task_id, flavor, true));
        h.set_live(&record.task_id, fake.clone());
        let cancelled = cancel(&h, &record.task_id, Some("user aborted"));
        let CancelOutcome::Cancelled {
            previous_status, ..
        } = cancelled
        else {
            panic!("expected cancelled, got {cancelled:?}");
        };
        assert_eq!(previous_status, TaskStatus::Running);
        assert_eq!(fake.aborts(), 1);
        assert_eq!(
            h.destroy_calls(),
            vec![(record.task_id.clone(), DestroyCause::Cancel)]
        );
        assert_eq!(h.load(&record.task_id).status, TaskStatus::Cancelled);
    }
}

#[test]
fn second_cancel_is_an_idempotent_noop_without_rerunning_destruction() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        h.to_running(&record);
        h.set_live(&record.task_id, FakeHandle::new(&record.task_id, flavor));
        cancel(&h, &record.task_id, None);
        let second = cancel(&h, &record.task_id, None);
        assert!(matches!(second, CancelOutcome::Noop { .. }), "{second:?}");
        assert_eq!(h.destroy_calls().len(), 1);
    }
}

#[test]
fn pending_child_queues_two_messages_and_delivers_in_order_after_start() {
    for flavor in FLAVORS {
        let h = harness();
        let record = h.seed_record();
        let first = send(&h, SendInput::new(&record.task_id, "first"));
        let second = send(&h, SendInput::new(&record.task_id, "second"));
        assert!(
            matches!(
                first,
                SendOutcome::Queued {
                    queue_position: 1,
                    ..
                }
            ),
            "{first:?}"
        );
        assert!(
            matches!(
                second,
                SendOutcome::Queued {
                    queue_position: 2,
                    ..
                }
            ),
            "{second:?}"
        );
        let fake = FakeHandle::new(&record.task_id, flavor);
        h.set_live(&record.task_id, fake.clone());
        h.engine.notify_started(&record.task_id).expect("notify");
        assert_eq!(fake.follow_ups(), vec!["first", "second"]);
    }
}

#[test]
fn cross_session_send_without_all_scope_is_scope_denied_naming_the_owner() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.set_live(
        &record.task_id,
        FakeHandle::new(&record.task_id, Flavor::InProcess),
    );
    let outcome = send(
        &h,
        SendInput {
            caller_session_id: Some("parent-2".to_string()),
            ..SendInput::new(&record.task_id, "hi")
        },
    );
    let SendOutcome::ScopeDenied {
        owning_session_id, ..
    } = outcome
    else {
        panic!("expected scope_denied, got {outcome:?}");
    };
    assert_eq!(owning_session_id, "parent-1");
}

#[test]
fn cross_session_send_with_all_scope_is_allowed() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.set_live(
        &record.task_id,
        FakeHandle::new(&record.task_id, Flavor::InProcess),
    );
    let outcome = send(
        &h,
        SendInput {
            caller_session_id: Some("parent-2".to_string()),
            all_scope: true,
            ..SendInput::new(&record.task_id, "hi")
        },
    );
    assert!(
        matches!(outcome, SendOutcome::Steered { .. }),
        "{outcome:?}"
    );
}

#[test]
fn unknown_selector_reports_not_found_with_tasks_suggestion() {
    let h = harness();
    let outcome = send(&h, SendInput::new("st_0000dead", "hi"));
    let SendOutcome::NotFound { suggestion, .. } = outcome else {
        panic!("expected not_found, got {outcome:?}");
    };
    assert!(suggestion.contains("/tasks"));
    assert!(suggestion.contains("task_output"));
    assert!(!suggestion.contains("task_list"));
}

#[test]
fn name_selector_resolves_to_the_record() {
    let h = harness();
    let record = h.seed(|input| input.name = Some("researcher".to_string()));
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let outcome = send(&h, steer_input("researcher", "go"));
    assert!(
        matches!(outcome, SendOutcome::Steered { .. }),
        "{outcome:?}"
    );
    assert_eq!(fake.steers(), vec!["go"]);
}

#[test]
fn pending_cancel_drops_the_queue_without_delivery() {
    let h = harness_with_dequeue(true);
    let record = h.seed_record();
    send(&h, SendInput::new(&record.task_id, "first"));
    send(&h, SendInput::new(&record.task_id, "second"));
    let cancelled = cancel(&h, &record.task_id, Some("not needed"));
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    h.engine.notify_started(&record.task_id).expect("notify");
    let CancelOutcome::Cancelled {
        previous_status, ..
    } = cancelled
    else {
        panic!("expected cancelled, got {cancelled:?}");
    };
    assert_eq!(previous_status, TaskStatus::Pending);
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Cancelled);
    assert_eq!(*lock(&h.dequeue_calls), vec![record.task_id.clone()]);
    assert_eq!(
        h.destroy_calls(),
        vec![(record.task_id.clone(), DestroyCause::Cancel)]
    );
    assert!(fake.follow_ups().is_empty());
    assert!(fake.steers().is_empty());
}

#[test]
fn pending_interrupt_is_a_noop_and_stays_pending() {
    let h = harness();
    let record = h.seed_record();
    let interrupted = h.engine.interrupt_task(&record.task_id).expect("interrupt");
    assert!(
        matches!(interrupted, InterruptOutcome::Noop { .. }),
        "{interrupted:?}"
    );
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Pending);
}

#[test]
fn drop_pending_discards_buffered_messages() {
    let h = harness();
    let record = h.seed_record();
    send(&h, SendInput::new(&record.task_id, "first"));
    send(&h, SendInput::new(&record.task_id, "second"));
    assert_eq!(pending_len(&h.load(&record.task_id)), 2);
    h.engine.drop_pending(&record.task_id).expect("drop");
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    h.engine.notify_started(&record.task_id).expect("notify");
    assert!(fake.follow_ups().is_empty());
    assert!(fake.steers().is_empty());
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

#[test]
fn durable_queue_drains_in_persisted_order_after_restart() {
    let h = harness();
    let record = h.seed_record();
    let first = send(&h, steer_input(&record.task_id, "first"));
    let second = send(&h, SendInput::new(&record.task_id, "second"));
    assert!(
        matches!(
            first,
            SendOutcome::Queued {
                queue_position: 1,
                ..
            }
        ),
        "{first:?}"
    );
    assert!(
        matches!(
            second,
            SendOutcome::Queued {
                queue_position: 2,
                ..
            }
        ),
        "{second:?}"
    );
    let persisted = h.load(&record.task_id).pending_steering.expect("queue");
    let messages: Vec<&str> = persisted
        .iter()
        .map(|entry| entry.message.as_str())
        .collect();
    assert_eq!(messages, vec!["first", "second"]);
    assert_eq!(persisted[0].deliver_as, DeliverAs::Steer);
    assert_eq!(persisted[1].deliver_as, DeliverAs::FollowUp);
    let restarted = h.restart();
    let tracked = FakeHandle::new(&record.task_id, Flavor::InProcess);
    restarted.set_live(&record.task_id, tracked.clone());
    restarted
        .engine
        .notify_started(&record.task_id)
        .expect("notify");
    assert_eq!(tracked.order(), vec!["steer:first", "followUp:second"]);
    assert_eq!(pending_len(&restarted.load(&record.task_id)), 0);
}

#[test]
fn pending_cancel_clears_persisted_queue_so_a_post_restart_start_delivers_nothing() {
    let h = harness();
    let record = h.seed_record();
    send(&h, SendInput::new(&record.task_id, "first"));
    send(&h, SendInput::new(&record.task_id, "second"));
    assert_eq!(pending_len(&h.load(&record.task_id)), 2);
    let cancelled = cancel(&h, &record.task_id, Some("not needed"));
    assert!(
        matches!(cancelled, CancelOutcome::Cancelled { .. }),
        "{cancelled:?}"
    );
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
    let restarted = h.restart();
    let tracked = FakeHandle::new(&record.task_id, Flavor::InProcess);
    restarted.set_live(&record.task_id, tracked.clone());
    restarted
        .engine
        .notify_started(&record.task_id)
        .expect("notify");
    assert!(tracked.order().is_empty());
}

fn stamp_cancel_requested(h: &Harness, task_id: &str) {
    h.store
        .mutate(task_id, |fresh| TaskRecord {
            cancel_requested: Some(crate::state::CancelRequest {
                requested_at: "2026-07-06T00:01:00.000Z".to_string(),
                reason: None,
            }),
            ..fresh.clone()
        })
        .expect("stamp cancel_requested");
}

#[test]
fn pending_cancel_refuses_send_to_a_running_task() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.set_live(
        &record.task_id,
        FakeHandle::new(&record.task_id, Flavor::InProcess),
    );
    stamp_cancel_requested(&h, &record.task_id);
    let outcome = send(&h, SendInput::new(&record.task_id, "go"));
    let SendOutcome::NotContinuable { reason, .. } = outcome else {
        panic!("expected not_continuable, got {outcome:?}");
    };
    assert_eq!(
        reason,
        format!(
            "Task {} has a pending cancel and will not run again.",
            record.task_id
        )
    );
}

#[test]
fn pending_cancel_makes_interrupt_a_noop() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    stamp_cancel_requested(&h, &record.task_id);
    let outcome = h.engine.interrupt_task(&record.task_id).expect("interrupt");
    let InterruptOutcome::Noop { reason, status, .. } = outcome else {
        panic!("expected noop, got {outcome:?}");
    };
    assert_eq!(status, TaskStatus::Running);
    assert_eq!(
        reason,
        format!(
            "Task {} has a pending cancel; it ends cancelled.",
            record.task_id
        )
    );
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Running);
}

#[test]
fn pending_cancel_does_not_drain_the_queue_on_start() {
    let h = harness();
    let record = h.seed_record();
    send(&h, SendInput::new(&record.task_id, "first"));
    h.to_running(&record);
    stamp_cancel_requested(&h, &record.task_id);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    h.engine.notify_started(&record.task_id).expect("notify");
    assert!(fake.follow_ups().is_empty());
    assert!(fake.steers().is_empty());
}

fn assert_suspended_send(transition: TaskTransition) {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.transition(&record.task_id, transition);
    let outcome = send(&h, SendInput::new(&record.task_id, "wake up"));
    let SendOutcome::NotContinuable { reason, .. } = outcome else {
        panic!("expected not_continuable, got {outcome:?}");
    };
    assert!(reason.contains("suspended - resumes when its session is resumed"));
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Running);
}

#[test]
fn persisted_only_suspended_child_is_not_continuable_without_revive() {
    assert_suspended_send(TaskTransition::PersistOnly {
        timestamp: now_iso(),
    });
}

#[test]
fn rpc_detached_suspended_child_is_not_continuable() {
    assert_suspended_send(TaskTransition::DetachRpc {
        timestamp: now_iso(),
    });
}

#[test]
fn malformed_persisted_entry_is_dropped_and_the_rest_deliver_in_order() {
    let h = harness();
    let record = h.seed_record();
    let path = h
        .store
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", record.task_id));
    let mut on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
    on_disk["pending_steering"] = serde_json::json!([
        { "id": "ps-1", "message": "first", "deliver_as": "followUp" },
        { "id": "ps-2" },
        { "id": "ps-3", "message": "third", "deliver_as": "steer" },
    ]);
    std::fs::write(&path, on_disk.to_string()).expect("write");
    let restarted = h.restart();
    let listed = restarted.store.list().expect("list");
    assert!(
        listed
            .records
            .iter()
            .any(|entry| entry.task_id == record.task_id)
    );
    assert!(listed.diagnostics.iter().any(|diagnostic| matches!(
        diagnostic,
        TaskRecordDiagnostic::ParseWarning { message, .. } if message.contains("pending_steering[1]")
    )));
    let tracked = FakeHandle::new(&record.task_id, Flavor::InProcess);
    restarted.set_live(&record.task_id, tracked.clone());
    restarted
        .engine
        .notify_started(&record.task_id)
        .expect("notify");
    assert_eq!(tracked.order(), vec!["followUp:first", "steer:third"]);
    assert_eq!(pending_len(&restarted.load(&record.task_id)), 0);
}

fn momus_reminder() -> &'static str {
    interaction_policy_for_agent("plan-reviewer")
        .expect("plan-reviewer policy")
        .send_denial_reminder
}

fn seed_momus(h: &Harness) -> TaskRecord {
    h.seed(|input| input.agent_type = Some("plan-reviewer".to_string()))
}

#[test]
fn running_momus_child_refuses_send_with_registry_reminder() {
    let h = harness();
    let record = seed_momus(&h);
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let outcome = send(&h, steer_input(&record.task_id, "steer attempt"));
    assert_eq!(
        outcome,
        SendOutcome::OneShotAgent {
            task_id: record.task_id.clone(),
            agent: "plan-reviewer".to_string(),
            message: momus_reminder().to_string(),
        }
    );
    assert!(fake.steers().is_empty());
    assert!(fake.follow_ups().is_empty());
}

#[test]
fn pending_momus_child_refuses_send_and_queues_nothing() {
    let h = harness();
    let record = seed_momus(&h);
    let outcome = send(&h, SendInput::new(&record.task_id, "pre-launch note"));
    let SendOutcome::OneShotAgent { message, .. } = outcome else {
        panic!("expected one_shot_agent, got {outcome:?}");
    };
    assert_eq!(message, momus_reminder());
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

#[test]
fn completed_momus_child_refuses_send_without_revive() {
    let h = harness();
    let record = seed_momus(&h);
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let outcome = send(&h, SendInput::new(&record.task_id, "revive attempt"));
    let SendOutcome::OneShotAgent { message, .. } = outcome else {
        panic!("expected one_shot_agent, got {outcome:?}");
    };
    assert_eq!(message, momus_reminder());
    assert!(fake.follow_ups().is_empty());
    assert!(lock(&h.revive_calls).is_empty());
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Completed);
}

#[test]
fn foreign_momus_child_without_all_scope_is_scope_denied_first() {
    let h = harness();
    let record = seed_momus(&h);
    h.to_running(&record);
    h.set_live(
        &record.task_id,
        FakeHandle::new(&record.task_id, Flavor::InProcess),
    );
    let outcome = send(
        &h,
        SendInput {
            caller_session_id: Some("parent-2".to_string()),
            ..SendInput::new(&record.task_id, "hi")
        },
    );
    let SendOutcome::ScopeDenied {
        owning_session_id, ..
    } = outcome
    else {
        panic!("expected scope_denied, got {outcome:?}");
    };
    assert_eq!(owning_session_id, "parent-1");
}

#[test]
fn foreign_momus_child_with_all_scope_gets_the_one_shot_refusal() {
    let h = harness();
    let record = seed_momus(&h);
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());
    let outcome = send(
        &h,
        SendInput {
            caller_session_id: Some("parent-2".to_string()),
            all_scope: true,
            ..SendInput::new(&record.task_id, "hi")
        },
    );
    let SendOutcome::OneShotAgent { message, .. } = outcome else {
        panic!("expected one_shot_agent, got {outcome:?}");
    };
    assert_eq!(message, momus_reminder());
    assert!(fake.steers().is_empty());
}

#[test]
fn paused_cancel_retains_previous_status() {
    let harness = harness();
    let mut record = harness.seed_record();
    record.status = TaskStatus::Paused;
    harness.store.replace(&record).expect("paused");
    let outcome = harness
        .engine
        .cancel_task(&record.task_id, None, CancelOptions::default())
        .expect("cancel");
    assert!(matches!(
        outcome,
        CancelOutcome::Cancelled {
            previous_status: TaskStatus::Paused,
            ..
        }
    ));
    assert_eq!(harness.load(&record.task_id).status, TaskStatus::Cancelled);
}
#[test]
fn held_send_intercepts_before_delivery_or_revival() {
    let harness = harness();
    let mut record = harness.seed_record();
    record.status = TaskStatus::Paused;
    harness.store.replace(&record).expect("paused");
    let mut port = port_for(
        &harness.store,
        &harness.live,
        Arc::clone(&harness.destruction),
        &harness.revive_calls,
        &harness.dequeue_calls,
        false,
    );
    port.send_while_run_held = Some(Arc::new(|record, message| {
        assert_eq!(message, "held message");
        Some(Ok(SendOutcome::Held {
            task_id: record.task_id.clone(),
            pause_seq: 2,
            entry_id: "entry".into(),
        }))
    }));
    let engine = SteeringEngine::new(port);
    assert!(matches!(
        engine
            .send_to_task(&SendInput::new(&record.task_id, "held message"))
            .expect("held"),
        SendOutcome::Held { pause_seq: 2, .. }
    ));
    assert_eq!(
        harness.load(&record.task_id).notification.run_epoch,
        record.notification.run_epoch
    );
    assert!(!engine.has_in_flight_send(&record.task_id));
}
#[test]
fn revival_folds_only_reported_or_partial_positive_finite_spend() {
    use crate::state::{CostReportStatus, TaskRunStats};
    let harness = harness();
    let mut record = harness.seed_record();
    record.status = TaskStatus::Completed;
    record.prior_runs_cost_usd = Some(1.0);
    for (status, cost, expected) in [
        (CostReportStatus::Reported, 0.5, 1.5),
        (CostReportStatus::Partial, 0.25, 1.25),
        (CostReportStatus::Unavailable, 4.0, 1.0),
        (CostReportStatus::Reported, f64::INFINITY, 1.0),
    ] {
        record.run_stats = Some(TaskRunStats {
            cost_status: Some(status),
            cost_usd: Some(cost),
            ..Default::default()
        });
        let revived = super::engine::build_revived(&record, now_iso());
        assert_eq!(revived.prior_runs_cost_usd, Some(expected));
        assert!(revived.run_stats.is_none());
        assert_eq!(revived.run_start_epoch, record.notification.run_epoch + 1);
    }
}

/// `steering/pending-steering.ts`: a queued entry reaches the child under its own entry id.
#[test]
fn queued_entries_are_delivered_under_their_own_ids() {
    let h = harness();
    let record = h.seed_record();
    send(&h, steer_input(&record.task_id, "first"));
    send(&h, SendInput::new(&record.task_id, "second"));
    let ids: Vec<String> = h
        .load(&record.task_id)
        .pending_steering
        .expect("queue")
        .into_iter()
        .map(|entry| entry.id)
        .collect();
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    h.set_live(&record.task_id, fake.clone());
    h.engine.notify_started(&record.task_id).expect("notify");
    assert_eq!(*lock(&fake.identities), ids);
    assert_eq!(fake.order(), vec!["steer:first", "followUp:second"]);
}

/// An unresponsive session keeps the queue: the drain is skipped while liveness is not running,
/// and an unresponsive refusal stops the drain with the entry still queued.
#[test]
fn an_unresponsive_session_keeps_the_queue() {
    use crate::state::host_liveness::HostLivenessStatus;
    let h = harness();
    let record = h.seed_record();
    send(&h, steer_input(&record.task_id, "first"));
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.liveness) = Some(HostLivenessStatus::Unresponsive { since: 1 });
    h.set_live(&record.task_id, fake.clone());
    h.engine.notify_started(&record.task_id).expect("notify");
    assert!(fake.steers().is_empty());
    assert_eq!(pending_len(&h.load(&record.task_id)), 1);
    *lock(&fake.liveness) = Some(HostLivenessStatus::Running);
    *lock(&fake.unresponsive) = true;
    h.engine.notify_started(&record.task_id).expect("notify");
    assert_eq!(pending_len(&h.load(&record.task_id)), 1);
    *lock(&fake.unresponsive) = false;
    h.engine.notify_started(&record.task_id).expect("notify");
    assert_eq!(fake.steers(), vec!["first"]);
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

/// `steering/engine.ts`: a non-running, non-`running`-status child sends nothing and answers a
/// retryable `unresponsive`; a running-status child would have queued instead.
#[test]
fn a_completed_child_whose_session_is_unresponsive_answers_retryable_unresponsive() {
    use crate::state::host_liveness::HostLivenessStatus;
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.liveness) = Some(HostLivenessStatus::Unresponsive { since: 1 });
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, SendInput::new(&record.task_id, "second pass"));

    let SendOutcome::Unresponsive {
        task_id, retryable, ..
    } = outcome
    else {
        panic!("expected unresponsive, got {outcome:?}");
    };
    assert_eq!(task_id, record.task_id);
    assert!(retryable);
    assert!(fake.follow_ups().is_empty());
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Completed);
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

/// omo #11347 (0dfd5cd532): a terminal-pending session never returns to running, so a child
/// whose record is no longer running gets the "closing, revives cold" reply and nothing is sent.
#[test]
fn a_completed_child_whose_session_is_closing_answers_that_it_revives_cold() {
    use crate::state::host_liveness::HostLivenessStatus;
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.liveness) = Some(HostLivenessStatus::TerminalPending {
        since: 1,
        escalated: false,
    });
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, SendInput::new(&record.task_id, "second pass"));

    let SendOutcome::Unresponsive {
        retryable, reason, ..
    } = outcome
    else {
        panic!("expected unresponsive, got {outcome:?}");
    };
    assert!(retryable);
    assert!(reason.contains("never returns to running"), "{reason}");
    assert!(reason.contains("revives it cold"), "{reason}");
    assert!(fake.follow_ups().is_empty());
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Completed);
    assert_eq!(pending_len(&h.load(&record.task_id)), 0);
}

/// A running-status child whose session is closing keeps the message queued (nothing is sent),
/// and the queue is not drained while the session stays terminal-pending.
#[test]
fn a_running_child_whose_session_is_closing_queues_and_keeps_the_message() {
    use crate::state::host_liveness::HostLivenessStatus;
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::Rpc);
    *lock(&fake.liveness) = Some(HostLivenessStatus::TerminalPending {
        since: 1,
        escalated: false,
    });
    h.set_live(&record.task_id, fake.clone());

    let outcome = send(&h, steer_input(&record.task_id, "queued"));

    assert!(
        matches!(outcome, SendOutcome::Queued { .. }),
        "expected queued, got {outcome:?}"
    );
    assert!(fake.steers().is_empty());
    assert_eq!(pending_len(&h.load(&record.task_id)), 1);
    h.engine.notify_started(&record.task_id).expect("notify");
    assert!(fake.steers().is_empty());
    assert_eq!(pending_len(&h.load(&record.task_id)), 1);
}

fn running_host_session_child(h: &Harness) -> TaskRecord {
    let record = h.seed(|input| {
        input.execution_mode = "process".to_string();
        input.runner_kind = Some(crate::state::RunnerKind::HostSession);
        input.host_session = Some(crate::state::HostSessionIdentity {
            socket: "/tmp/host.sock".to_string(),
            routing_id: "rpc-1".to_string(),
            session_path: "/tmp/unhandled-host-session.jsonl".to_string(),
            instance_id: "inst-1".to_string(),
            daemon_pid: None,
            effect_seq: None,
            adopted_entry_id: None,
        });
    });
    h.to_running(&record);
    h.load(&record.task_id)
}

fn scripted_host_cancel(h: &Harness, end: HostSessionEnd) -> Arc<ScriptedHostCancel> {
    let port = Arc::new(ScriptedHostCancel {
        end,
        drivers: Mutex::default(),
    });
    *lock(&h.destruction.host_cancel) = Some(port.clone());
    port
}

/// omo#11765: a host-session child this process holds no handle for is cancelled only once the
/// lifecycle confirmed its session ended; until then the cancel stays pending on the record and the
/// lifecycle's driver finishes it.
#[test]
fn cancel_of_an_unhandled_host_session_child_waits_for_its_confirmed_end() {
    let h = harness();
    let port = scripted_host_cancel(&h, HostSessionEnd::NotEnded("close_refused"));
    let record = running_host_session_child(&h);

    let outcome = cancel(&h, &record.task_id, Some("stop"));

    assert_eq!(
        outcome,
        CancelOutcome::CancelPending {
            task_id: record.task_id.clone(),
            previous_status: TaskStatus::Running,
            reason: "close_refused".to_string(),
        }
    );
    let pending = h.load(&record.task_id);
    assert_eq!(pending.status, TaskStatus::Running);
    assert!(pending.cancel_requested.is_some());
    assert!(h.destroy_calls().is_empty());

    let driver = lock(&port.drivers).pop().expect("the driver took the stop");
    driver.ended();
    driver.settle();

    assert_eq!(h.load(&record.task_id).status, TaskStatus::Cancelled);
    assert_eq!(
        h.destroy_calls(),
        vec![(record.task_id.clone(), DestroyCause::Cancel)]
    );
    assert_eq!(
        cancel(&h, &record.task_id, None),
        CancelOutcome::Noop {
            task_id: record.task_id.clone(),
            status: TaskStatus::Cancelled,
            reason: format!("Task {} is already cancelled.", record.task_id),
        }
    );
}

#[test]
fn cancel_of_an_unhandled_host_session_child_whose_end_is_confirmed_cancels_at_once() {
    let h = harness();
    let port = scripted_host_cancel(&h, HostSessionEnd::Ended(HostSessionEndVia::CloseSession));
    let record = running_host_session_child(&h);

    let outcome = cancel(&h, &record.task_id, None);

    assert_eq!(
        outcome,
        CancelOutcome::Cancelled {
            task_id: record.task_id.clone(),
            previous_status: TaskStatus::Running,
        }
    );
    assert_eq!(h.load(&record.task_id).status, TaskStatus::Cancelled);
    assert_eq!(
        h.destroy_calls(),
        vec![(record.task_id.clone(), DestroyCause::Cancel)]
    );
    assert!(lock(&port.drivers).is_empty());
}

#[test]
fn cancel_of_an_unhandled_host_session_child_without_a_lifecycle_port_stays_pending() {
    let h = harness();
    let record = running_host_session_child(&h);

    let outcome = cancel(&h, &record.task_id, None);
    let repeat = cancel(&h, &record.task_id, None);

    let pending = CancelOutcome::CancelPending {
        task_id: record.task_id.clone(),
        previous_status: TaskStatus::Running,
        reason: CANCEL_PENDING_REASON.to_string(),
    };
    assert_eq!(outcome, pending);
    assert_eq!(repeat, pending);
    assert!(h.load(&record.task_id).cancel_requested.is_some());
    assert!(h.destroy_calls().is_empty());
}

// ---- steering/pending-steering-empty-drain.test.ts (#10399) ----

#[test]
fn given_a_started_task_with_no_queued_steers_when_notify_started_runs_then_a_send_steers_the_live_child()
 {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("notify");
    let outcome = send(&h, steer_input(&record.task_id, "first"));

    assert!(
        matches!(outcome, SendOutcome::Steered { .. }),
        "{outcome:?}"
    );
    assert_eq!(fake.steers(), vec!["first"]);
    assert_eq!(h.load(&record.task_id).pending_steering, None);
}

#[test]
fn given_only_pool_assignments_queued_when_notify_started_runs_then_they_stay_queued_for_their_worker_turn()
 {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    let assignment = PendingSteeringEntry {
        workpool: Some(crate::state::PendingSteeringWorkpoolMetadata {
            pool_id: "pool-1".to_string(),
            generation: 1,
            item_id: "item-1".to_string(),
            key: "key-1".to_string(),
            run_epoch: 0,
        }),
        ..PendingSteeringEntry::new(
            "item-1".to_string(),
            "{\"items\":[]}".to_string(),
            DeliverAs::FollowUp,
        )
    };
    h.store
        .mutate(&record.task_id, |fresh| TaskRecord {
            pending_steering: Some(vec![assignment.clone()]),
            ..fresh.clone()
        })
        .expect("persist the assignment");
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());

    h.engine.notify_started(&record.task_id).expect("notify");

    assert!(fake.follow_ups().is_empty());
    assert!(fake.steers().is_empty());
    assert_eq!(
        h.load(&record.task_id).pending_steering,
        Some(vec![assignment])
    );
}

/// A port that leaves the fenced destruction at its default.
#[derive(Default)]
struct UnfencedDestruction {
    calls: Mutex<Vec<(String, DestroyCause)>>,
}

impl DestructionPort for UnfencedDestruction {
    fn destroy_resident_task(&self, task_id: &str, cause: DestroyCause) -> Result<(), HostError> {
        lock(&self.calls).push((task_id.to_string(), cause));
        Ok(())
    }
}

#[test]
fn given_a_destruction_port_without_fencing_when_recovery_detach_runs_then_nothing_is_destroyed() {
    let destruction = UnfencedDestruction::default();
    let handle = FakeHandle::new("st_00000001", Flavor::InProcess);

    destruction
        .destroy_resident_task_if_current(
            "st_00000001",
            DestroyCause::RecoveryDetach,
            &(Arc::clone(&handle) as Arc<dyn ManagedChildHandle>),
        )
        .expect("the default fenced destruction is a no-op");

    assert!(lock(&destruction.calls).is_empty());
    assert!(handle.order().is_empty());
}

// --- an isolated task takes no message once it ends (omo #17825) ---------------------------------

fn isolated_spec() -> crate::state::TaskIsolationSpec {
    crate::state::TaskIsolationSpec {
        backend: isolation_core::BackendKind::Rcopy,
        fell_back: None,
        merged_dir: "/tmp/clone".to_string(),
        base_dir: "/tmp/base".to_string(),
        mode: crate::state::IsolationMergeMode::Patch,
        apply: true,
    }
}

fn applied_merge_result() -> crate::state::IsolationMergeResult {
    crate::state::IsolationMergeResult {
        kind: crate::state::IsolationMergeKind::Applied,
        changes_applied: true,
        duration_ms: Some(1),
        patch_path: None,
        error: None,
        reason: None,
        summary_path: None,
        files_changed: None,
        nested_patch_paths: None,
        branch_name: None,
        partial: None,
        conflict: None,
        manual_command: None,
        retained_dir: None,
    }
}

fn mark_isolated(
    h: &Harness,
    task_id: &str,
    merge_result: Option<crate::state::IsolationMergeResult>,
) {
    h.store
        .mutate(task_id, |fresh| TaskRecord {
            isolation: Some(crate::state::IsolationRecord {
                spec: isolated_spec(),
                merge_result,
            }),
            ..fresh.clone()
        })
        .expect("isolation record");
}

fn engine_with_settling(h: &Harness, settling: bool) -> SteeringEngine {
    let mut port = port_for(
        &h.store,
        &h.live,
        Arc::clone(&h.destruction),
        &h.revive_calls,
        &h.dequeue_calls,
        false,
    );
    port.is_settling_isolation = Some(Arc::new(move |_| settling));
    SteeringEngine::new(port)
}

#[test]
fn given_an_ended_isolated_task_when_it_gets_another_message_then_the_send_is_refused_and_says_what_to_do()
 {
    let h = harness();
    let record = h.seed_record();
    h.to_completed(&record);
    mark_isolated(&h, &record.task_id, Some(applied_merge_result()));
    let before = h.load(&record.task_id);

    let outcome = h
        .engine
        .send_to_task(&SendInput::new(&record.task_id, "one more file"))
        .expect("send");

    match outcome {
        SendOutcome::NotContinuable { reason, .. } => {
            assert!(reason.starts_with("isolated_not_revivable: "), "{reason}");
            assert!(reason.contains("new task"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(h.load(&record.task_id), before);
}

#[test]
fn given_an_isolated_task_whose_changes_are_being_captured_when_it_gets_a_message_then_the_send_is_refused()
 {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    mark_isolated(&h, &record.task_id, None);
    let engine = engine_with_settling(&h, true);

    let outcome = engine
        .send_to_task(&steer_input(&record.task_id, "one more file"))
        .expect("send");

    match outcome {
        SendOutcome::NotContinuable { reason, .. } => {
            assert!(reason.starts_with("isolated_not_revivable: "), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn given_an_isolated_task_that_still_works_when_it_gets_a_message_then_the_child_receives_it() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    mark_isolated(&h, &record.task_id, None);
    let fake = FakeHandle::new(&record.task_id, Flavor::InProcess);
    h.set_live(&record.task_id, fake.clone());

    let outcome = h
        .engine
        .send_to_task(&steer_input(&record.task_id, "one more file"))
        .expect("send");

    assert!(
        matches!(outcome, SendOutcome::Steered { .. }),
        "{outcome:?}"
    );
    assert_eq!(fake.steers(), vec!["one more file"]);
}

#[test]
fn given_a_paused_isolated_task_when_it_gets_a_message_then_its_checkout_is_not_called_closed() {
    let h = harness();
    let record = h.seed_record();
    h.to_running(&record);
    h.transition(
        &record.task_id,
        TaskTransition::Pause {
            timestamp: now_iso(),
        },
    );
    mark_isolated(&h, &record.task_id, None);

    let outcome = h
        .engine
        .send_to_task(&SendInput::new(&record.task_id, "one more file"))
        .expect("send");

    match outcome {
        SendOutcome::NotContinuable { reason, .. } => {
            assert!(!reason.starts_with("isolated_not_revivable: "), "{reason}");
        }
        other => panic!("expected not_continuable, got {other:?}"),
    }
}
