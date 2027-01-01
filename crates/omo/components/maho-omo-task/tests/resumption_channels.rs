use maho_ext_api::EventBus;
use maho_omo_task::resumption_channel_emitter::{
    OwnedResumptionChannels, QueuedResumptionChannelEmitter, RESUMPTION_CHANNEL_STATE_EVENT,
    ResumptionChannelClock, ResumptionChannelEmitter, ResumptionChannelManager, SilenceCheckCancel,
    SilenceCheckRun,
};
use senpi_task::state::{TaskRecord, TaskRecordInput, TaskStatus, create_task_record};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

struct Manager(Mutex<Vec<TaskRecord>>);
#[test]
fn background_and_terminal_records_skip_ownership_and_empty_event_bus_is_safe() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingManager {
        records: Vec<TaskRecord>,
        lookups: Arc<AtomicUsize>,
    }
    impl ResumptionChannelManager for CountingManager {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.records.clone()
        }
        fn was_background(&self, id: &str) -> bool {
            id == "background"
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            false
        }
    }
    let mut background = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    background.task_id = "background".into();
    let mut terminal = background.clone();
    terminal.task_id = "terminal".into();
    terminal.status = TaskStatus::Completed;
    let mut foreground = background.clone();
    foreground.task_id = "foreground".into();
    let lookups = Arc::new(AtomicUsize::new(0));
    let mut emitter = ResumptionChannelEmitter::new(
        EventBus::default(),
        Arc::new(CountingManager {
            records: vec![background, terminal, foreground],
            lookups: lookups.clone(),
        }),
        Arc::new(|| Some("session".into())),
    );
    emitter.emit_if_changed();
    assert_eq!(lookups.load(Ordering::SeqCst), 0);
    emitter.emit_session_start();
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    emitter.emit_if_changed();
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
    emitter.emit_shutdown();
    emitter.emit_if_changed();
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
}
#[test]
fn production_manager_resolves_owned_members_from_real_runtime() {
    use maho_omo_task::resumption_channel_emitter::TaskResumptionChannelManager;
    use senpi_task::{
        manager::{
            create_task_manager,
            types::{
                ManagedRunner, ManagedRunnerResult, ManagedRunners, ManagedStartSpec,
                ResolvedChildPlan, TaskManagerOptions,
            },
        },
        store::{StateDirConfig, TaskRecordStore},
        team::{
            liveness_ownership::TeamMemberOwnershipDeps,
            normalize::normalize_senpi_team_spec,
            runtime_config::{TeamTaskBounds, to_team_core_config},
            storage::team_storage_base_dir,
        },
    };
    struct NoLaunch;
    impl ManagedRunner for NoLaunch {
        fn start(&self, _: &ManagedStartSpec) -> ManagedRunnerResult {
            panic!("unexpected launch")
        }
    }
    let root = tempfile::tempdir().expect("root");
    let state_dir = StateDirConfig {
        project_dir: root.path().into(),
        task_state_dir: None,
    };
    let store = TaskRecordStore::new(&state_dir);
    let bounds = TeamTaskBounds {
        max_members: 4,
        max_parallel_members: 2,
        max_wall_clock_minutes: 10,
    };
    let config = to_team_core_config(
        &bounds,
        &team_storage_base_dir(&state_dir).to_string_lossy(),
    )
    .expect("config");
    let spec = normalize_senpi_team_spec(
        &json!({"members":[{"name":"beta","kind":"category","category":"quick","prompt":"work"}]}),
        "squad",
        None,
    )
    .expect("spec");
    let runtime = team_core::team_state_store::create_runtime_state(
        &spec,
        Some("parent"),
        team_core::types::SpecSource::Project,
        &config,
    )
    .expect("runtime");
    let record = create_task_record(
        TaskRecordInput {
            parent_session_id: "parent".into(),
            name: Some(format!("team:{}:beta", runtime.team_run_id)),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    store.save(&record).expect("save");
    let manager = create_task_manager(TaskManagerOptions::new(
        store,
        ManagedRunners {
            in_process: Arc::new(NoLaunch),
            process: Arc::new(NoLaunch),
        },
        Arc::new(|_| {
            Ok(ResolvedChildPlan {
                model: "faux/faux".into(),
                ..Default::default()
            })
        }),
        root.path().to_string_lossy(),
    ));
    let view = TaskResumptionChannelManager {
        manager: Arc::new(manager),
        ownership: TeamMemberOwnershipDeps {
            state_dir,
            team_bounds: bounds,
            load_runtime_state: None,
        },
        owned_workpool_task_ids: None,
    };
    assert_eq!(view.list("parent"), vec![record.clone()]);
    assert!(view.list("foreign").is_empty());
    assert!(!view.was_background(&record.task_id));
    assert!(view.is_owned_team_member(&record, "parent"));
    assert!(!view.is_owned_team_member(&record, "foreign"));
    let events = EventBus::default();
    let received = Arc::new(Mutex::new(vec![]));
    let sink = received.clone();
    let _subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| sink.lock().expect("events").push(event.clone())),
    );
    let mut emitter =
        ResumptionChannelEmitter::new(events, Arc::new(view), Arc::new(|| Some("parent".into())));
    emitter.emit_session_start();
    {
        let events = received.lock().expect("events");
        assert_eq!(events[0]["activeCount"], 1);
        assert_eq!(events[0]["channels"][0]["id"], record.task_id);
    }
    emitter.emit_shutdown();
    assert_eq!(received.lock().expect("events")[1]["activeCount"], 0);
}
impl ResumptionChannelManager for Manager {
    fn list(&self, _: &str) -> Vec<TaskRecord> {
        self.0.lock().expect("valid test state").clone()
    }
    fn was_background(&self, id: &str) -> bool {
        id == "background"
    }
    fn is_owned_team_member(&self, record: &TaskRecord, _: &str) -> bool {
        record.task_id == "owned"
    }
}

#[test]
fn publishes_only_count_changes_for_background_and_owned_nonterminal_tasks() {
    let mut record = create_task_record(
        TaskRecordInput {
            parent_session_id: "session".into(),
            root_session_id: "session".into(),
            execution_mode: "in-process".into(),
            model: "faux/faux-1".into(),
            ..Default::default()
        },
        Some(1),
    )
    .expect("valid test state");
    record.status = TaskStatus::Running;
    let mut background = record.clone();
    background.task_id = "background".into();
    let mut owned = record.clone();
    owned.task_id = "owned".into();
    record.task_id = "foreground".into();
    let manager = Arc::new(Manager(Mutex::new(vec![background, owned, record])));
    let events = EventBus::default();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let _subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| {
            sink.lock().expect("valid test state").push(event.clone());
        }),
    );
    let mut emitter =
        ResumptionChannelEmitter::new(events, manager.clone(), Arc::new(|| Some("session".into())));
    emitter.emit_if_changed();
    assert!(captured.lock().expect("valid test state").is_empty());
    emitter.emit_session_start();
    assert_eq!(
        captured.lock().expect("valid test state")[0]["activeCount"],
        2
    );
    emitter.emit_if_changed();
    assert_eq!(captured.lock().expect("valid test state").len(), 1);
    manager.0.lock().expect("valid test state")[0].status = TaskStatus::Completed;
    emitter.emit_if_changed();
    assert_eq!(
        captured.lock().expect("valid test state")[1]["activeCount"],
        1
    );
    emitter.emit_shutdown();
    assert_eq!(
        captured.lock().expect("valid test state")[2]["activeCount"],
        0
    );
    emitter.emit_if_changed();
    assert_eq!(captured.lock().expect("valid test state").len(), 3);
}
#[test]
fn missing_session_publishes_empty_start_and_shutdown() {
    let events = EventBus::default();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let _subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |value| sink.lock().expect("events").push(value.clone())),
    );
    let mut emitter = ResumptionChannelEmitter::new(
        events,
        Arc::new(Manager(Mutex::new(vec![]))),
        Arc::new(|| None),
    );
    emitter.emit_session_start();
    emitter.emit_shutdown();
    assert_eq!(
        *captured.lock().expect("events"),
        vec![
            serde_json::json!({"source":"senpi-task","kind":"children","activeCount":0,"items":[],"channels":[],"stalled":[],"silent":[]});
            2
        ]
    );
}
#[test]
fn started_channel_preserves_task_identity_description_and_creation_timestamp() {
    let mut record = create_task_record(
        TaskRecordInput {
            parent_session_id: "session".into(),
            task_summary: Some("Inspect continuation timing".into()),
            ..Default::default()
        },
        Some(1000),
    )
    .expect("record");
    record.task_id = "background".into();
    record.created_at = "1970-01-01T00:00:01.000Z".into();
    let events = EventBus::default();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let _subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |value| sink.lock().expect("events").push(value.clone())),
    );
    let mut emitter = ResumptionChannelEmitter::new(
        events,
        Arc::new(Manager(Mutex::new(vec![record]))),
        Arc::new(|| Some("session".into())),
    );
    emitter.emit_session_start();
    assert_eq!(
        captured.lock().expect("events")[0]["channels"][0],
        serde_json::json!({"id":"background","description":"Inspect continuation timing","startedAtMs":1000})
    );
}
#[test]
fn terminal_owned_member_never_keeps_wake_channel_alive() {
    let mut record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    record.task_id = "owned".into();
    record.status = TaskStatus::Completed;
    let events = EventBus::default();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let _subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |value| sink.lock().expect("events").push(value.clone())),
    );
    let mut emitter = ResumptionChannelEmitter::new(
        events,
        Arc::new(Manager(Mutex::new(vec![record]))),
        Arc::new(|| Some("session".into())),
    );
    emitter.emit_session_start();
    assert_eq!(captured.lock().expect("events")[0]["activeCount"], 0);
}

// --- what the task channels tell a waiting parent (omo 95225be126, 1c116c3f12) ------------------

struct FakeScheduled {
    at: i64,
    run: SilenceCheckRun,
}

struct FakeCancel {
    scheduled: Arc<Mutex<Option<FakeScheduled>>>,
    at: i64,
}

impl SilenceCheckCancel for FakeCancel {
    fn cancel(&self) {
        let mut scheduled = self.scheduled.lock().expect("scheduled");
        if scheduled.as_ref().is_some_and(|item| item.at == self.at) {
            *scheduled = None;
        }
    }
}

/// A clock the test moves by hand; `after` records the one pending check.
struct FakeClock {
    now: Arc<Mutex<i64>>,
    scheduled: Arc<Mutex<Option<FakeScheduled>>>,
}

impl FakeClock {
    fn new(start: i64) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
            scheduled: Arc::new(Mutex::new(None)),
        }
    }

    fn clock(&self) -> ResumptionChannelClock {
        let now = Arc::clone(&self.now);
        let now_for_after = Arc::clone(&self.now);
        let scheduled = Arc::clone(&self.scheduled);
        ResumptionChannelClock {
            now: Arc::new(move || *now.lock().expect("clock")),
            after: Arc::new(move |delay_ms, run| -> Arc<dyn SilenceCheckCancel> {
                let at = *now_for_after.lock().expect("clock") + delay_ms;
                *scheduled.lock().expect("scheduled") = Some(FakeScheduled {
                    at,
                    run: Arc::clone(&run),
                });
                Arc::new(FakeCancel {
                    scheduled: Arc::clone(&scheduled),
                    at,
                })
            }),
        }
    }

    fn set_now(&self, now: i64) {
        *self.now.lock().expect("clock") = now;
    }

    fn scheduled_at(&self) -> Option<i64> {
        self.scheduled
            .lock()
            .expect("scheduled")
            .as_ref()
            .map(|item| item.at)
    }

    /// Fires the pending check if its due time has come, returning its run callback.
    fn fire_due(&self) -> Option<SilenceCheckRun> {
        let now = *self.now.lock().expect("clock");
        let mut scheduled = self.scheduled.lock().expect("scheduled");
        let due = scheduled.as_ref().filter(|item| item.at <= now)?;
        let run = Arc::clone(&due.run);
        *scheduled = None;
        Some(run)
    }
}

struct LivenessManager {
    records: Mutex<Vec<TaskRecord>>,
    state_dir: Option<std::path::PathBuf>,
}

impl ResumptionChannelManager for LivenessManager {
    fn list(&self, _: &str) -> Vec<TaskRecord> {
        self.records.lock().expect("records").clone()
    }
    fn was_background(&self, _: &str) -> bool {
        true
    }
    fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
        false
    }
    fn state_dir(&self) -> Option<std::path::PathBuf> {
        self.state_dir.clone()
    }
}

fn liveness_child() -> TaskRecord {
    let mut record = create_task_record(
        TaskRecordInput {
            parent_session_id: "parent-session".into(),
            root_session_id: "parent-session".into(),
            depth: 1,
            execution_mode: "in-process".into(),
            model: "omo-mock/mock-1".into(),
            task_summary: Some("Run the suite".into()),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    record.status = TaskStatus::Running;
    record.task_id = "st_00000001".into();
    record.created_at = "2026-12-27T00:00:00.000Z".into();
    record
}

const LIVENESS_START_MS: i64 = 1_798_329_600_000; // 2026-12-27T00:00:00.000Z
const LIVENESS_MINUTE: i64 = 60_000;

struct LivenessHarness {
    emitter: Arc<QueuedResumptionChannelEmitter>,
    manager: Arc<LivenessManager>,
    clock: FakeClock,
    published: Arc<Mutex<Vec<serde_json::Value>>>,
    due_calls: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
    _subscription: maho_ext_api::BusSubscription,
}

fn liveness_harness(records: Vec<TaskRecord>) -> LivenessHarness {
    let dir = tempfile::tempdir().expect("state dir");
    let state_dir = Some(dir.path().to_path_buf());
    liveness_harness_with(records, state_dir, dir)
}

fn liveness_harness_without_state_dir(records: Vec<TaskRecord>) -> LivenessHarness {
    let dir = tempfile::tempdir().expect("state dir");
    liveness_harness_with(records, None, dir)
}

fn liveness_harness_with(
    records: Vec<TaskRecord>,
    state_dir: Option<std::path::PathBuf>,
    dir: tempfile::TempDir,
) -> LivenessHarness {
    let manager = Arc::new(LivenessManager {
        records: Mutex::new(records),
        state_dir,
    });
    let events = EventBus::default();
    let published = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&published);
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |value| sink.lock().expect("events").push(value.clone())),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("parent-session".into())),
    );
    let clock = FakeClock::new(LIVENESS_START_MS);
    emitter.set_clock(clock.clock());
    let due_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&due_calls);
    emitter.set_silence_due(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    LivenessHarness {
        emitter,
        manager,
        clock,
        published,
        due_calls,
        _dir: dir,
        _subscription: subscription,
    }
}

fn published(h: &LivenessHarness) -> Vec<serde_json::Value> {
    h.published.lock().expect("events").clone()
}

#[tokio::test]
async fn given_a_child_waiting_for_input_when_published_then_it_counts_and_is_named_as_stalled_then_clears()
 {
    use senpi_task::state::{AwaitingInputReason, TaskAwaitingInput};
    let mut child = liveness_child();
    child.awaiting_input = Some(TaskAwaitingInput {
        reason: AwaitingInputReason::ResumedTurnAborted,
        since: "2026-12-27T00:00:00.000Z".into(),
    });
    let h = liveness_harness(vec![child]);
    h.emitter.emit_session_start().await;
    h.manager.records.lock().expect("records")[0].awaiting_input = None;
    h.emitter.emit_if_changed().await;

    let events = published(&h);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["activeCount"], 1);
    assert_eq!(events[0]["stalled"][0]["id"], "st_00000001");
    assert_eq!(events[0]["stalled"][0]["description"], "Run the suite");
    assert!(
        events[0]["stalled"][0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("resumed, waiting for input:")),
        "{}",
        events[0]["stalled"][0]["reason"]
    );
    assert_eq!(events[0]["silent"], json!([]));
    assert_eq!(events[1]["stalled"], json!([]));
    assert_eq!(events[1]["silent"], json!([]));
}

#[tokio::test]
async fn given_a_child_silent_for_two_hours_when_the_time_is_over_then_it_is_named_once_with_its_last_activity()
 {
    let h = liveness_harness(vec![liveness_child()]);
    h.emitter.emit_session_start().await;
    assert_eq!(
        h.clock.scheduled_at(),
        Some(LIVENESS_START_MS + 2 * 60 * LIVENESS_MINUTE)
    );

    // The child writes a line ten minutes in: its last activity moves.
    h.clock.set_now(LIVENESS_START_MS + 10 * LIVENESS_MINUTE);
    let log = h._dir.path().join("logs");
    std::fs::create_dir_all(&log).expect("logs dir");
    let file = std::fs::File::create(log.join("st_00000001.jsonl")).expect("log");
    file.set_times(std::fs::FileTimes::new().set_modified(
        std::time::UNIX_EPOCH
            + std::time::Duration::from_millis(
                u64::try_from(LIVENESS_START_MS + 10 * LIVENESS_MINUTE).expect("ms"),
            ),
    ))
    .expect("mtime");
    h.emitter.emit_if_changed().await;
    assert_eq!(
        h.clock.scheduled_at(),
        Some(LIVENESS_START_MS + 2 * 60 * LIVENESS_MINUTE + 10 * LIVENESS_MINUTE)
    );

    // Two hours after that activity: the check is due and names the child once.
    h.clock.set_now(LIVENESS_START_MS + 130 * LIVENESS_MINUTE);
    let run = h.clock.fire_due().expect("due silence check");
    run();
    assert_eq!(h.due_calls.load(Ordering::SeqCst), 1);
    h.emitter.emit_if_changed().await;
    let events = published(&h);
    let last = events.last().expect("event");
    assert_eq!(last["activeCount"], 1);
    assert_eq!(
        last["silent"],
        json!([{"id":"st_00000001","description":"Run the suite","sinceMs":LIVENESS_START_MS + 10 * LIVENESS_MINUTE}])
    );
    assert_eq!(last["stalled"], json!([]));

    // Two more hours without new activity: the next check still names nothing new.
    let published_count = published(&h).len();
    h.clock.set_now(LIVENESS_START_MS + 250 * LIVENESS_MINUTE);
    let run = h.clock.fire_due().expect("second due silence check");
    run();
    assert_eq!(h.due_calls.load(Ordering::SeqCst), 2);
    h.emitter.emit_if_changed().await;
    assert_eq!(published(&h).len(), published_count);
}

#[tokio::test]
async fn given_a_session_that_ends_when_time_passes_then_nothing_is_published_any_more() {
    let h = liveness_harness(vec![liveness_child()]);
    h.emitter.emit_session_start().await;
    h.emitter.emit_shutdown().await;
    assert_eq!(
        h.clock.scheduled_at(),
        None,
        "the shutdown cancels the silence check"
    );
    assert_eq!(published(&h).last().expect("shutdown")["activeCount"], 0);
    assert_eq!(
        published(&h).last().expect("shutdown")["stalled"],
        json!([])
    );
    assert_eq!(published(&h).last().expect("shutdown")["silent"], json!([]));
    h.clock
        .set_now(LIVENESS_START_MS + 24 * 60 * LIVENESS_MINUTE);
    assert!(h.clock.fire_due().is_none());
    assert_eq!(published(&h).len(), 2);
}

#[tokio::test]
async fn given_no_state_dir_when_the_child_is_old_then_the_silence_check_is_disabled() {
    let h = liveness_harness_without_state_dir(vec![liveness_child()]);
    h.emitter.emit_session_start().await;
    assert_eq!(h.clock.scheduled_at(), None);
    assert_eq!(published(&h)[0]["silent"], json!([]));

    h.clock
        .set_now(LIVENESS_START_MS + 3 * 60 * LIVENESS_MINUTE);
    h.emitter.emit_if_changed().await;
    assert_eq!(published(&h).len(), 1);
    assert_eq!(h.clock.scheduled_at(), None);

    h.emitter.emit_session_start().await;
    let events = published(&h);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["silent"], json!([]));
    assert_eq!(events[1]["stalled"], json!([]));
    assert_eq!(h.clock.scheduled_at(), None);
}

#[tokio::test]
async fn owned_resumption_channels_publish_a_silent_child_once_through_the_silence_due_worker() {
    let dir = tempfile::tempdir().expect("state dir");
    let manager = Arc::new(LivenessManager {
        records: Mutex::new(vec![liveness_child()]),
        state_dir: Some(dir.path().to_path_buf()),
    });
    let events = EventBus::default();
    let (sender, receiver) = std::sync::mpsc::channel();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |value| {
            let _ = sender.send(value.clone());
        }),
    );
    let owner =
        OwnedResumptionChannels::new(events, manager, Arc::new(|| Some("parent-session".into())))
            .expect("owner");
    let clock = FakeClock::new(LIVENESS_START_MS);
    owner.set_clock(clock.clock());
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("start deadline")
    .expect("start");
    let first = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("start event");
    assert_eq!(first["silent"], json!([]));
    assert_eq!(
        clock.scheduled_at(),
        Some(LIVENESS_START_MS + 2 * 60 * LIVENESS_MINUTE)
    );

    // The silence check fires through OwnedResumptionChannels' silence_due -> submit_job wiring.
    clock.set_now(LIVENESS_START_MS + 130 * LIVENESS_MINUTE);
    let run = clock.fire_due().expect("due silence check");
    run();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("barrier deadline")
    .expect("barrier");
    let silent = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("silent event");
    assert_eq!(
        silent["silent"],
        json!([{"id":"st_00000001","description":"Run the suite","sinceMs":LIVENESS_START_MS}])
    );
    let barrier = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("barrier event");
    assert_eq!(barrier["silent"], silent["silent"]);

    // Two more hours without activity: the next check publishes nothing new.
    clock.set_now(LIVENESS_START_MS + 250 * LIVENESS_MINUTE);
    let run = clock.fire_due().expect("second due silence check");
    run();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("second barrier deadline")
    .expect("second barrier");
    let second_barrier = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("second barrier event");
    assert_eq!(second_barrier["silent"], silent["silent"]);
    assert!(matches!(
        receiver.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(subscription);
    owner.dispose();
}
