use crate::support;
use maho_ext_api::{BackgroundTaskStatus, ExtensionMode};
use maho_omo_task::{
    runtime_context::TaskRuntimeContext,
    status_ui::{StatusUiManager, StatusUiTimers, TaskStatusUi},
};
use senpi_task::{
    manager::child_handle::{ManagedChildListener, Unsubscribe},
    state::{TaskRecord, TaskRecordInput, TaskStatus, create_task_record},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
type TimerCallback = Box<dyn FnOnce() + Send>;
#[derive(Default)]
struct Timers {
    next: Mutex<u64>,
    pending: Mutex<BTreeMap<u64, TimerCallback>>,
}
impl StatusUiTimers for Timers {
    fn set(&self, callback: TimerCallback, ms: u64) -> u64 {
        // Two timer kinds share this seam (upstream status-ui.ts): the sync
        // debounce keeps DEFAULT_DEBOUNCE_MS = 250, while the live repaint
        // waits for the next shared 90ms boundary from the fixture clock
        // (omo 53bda65e39: now = 1000ms -> 1080ms, i.e. 80).
        let live_refresh = utils::delay_to_next_loading_spinner_frame(1000);
        assert!(
            ms == 250 || ms == live_refresh,
            "unexpected timer delay {ms}: expected debounce 250 or live refresh {live_refresh}"
        );
        let mut next = self.next.lock().expect("next");
        *next += 1;
        self.pending
            .lock()
            .expect("pending")
            .insert(*next, callback);
        *next
    }
    fn clear(&self, id: u64) {
        self.pending.lock().expect("pending").remove(&id);
    }
}
impl Timers {
    fn fire(&self) {
        let callbacks = std::mem::take(&mut *self.pending.lock().expect("pending"));
        for (_, callback) in callbacks {
            callback();
        }
    }
    fn count(&self) -> usize {
        self.pending.lock().expect("pending").len()
    }
}
struct Manager {
    records: Mutex<Vec<TaskRecord>>,
    background: bool,
    listeners: Arc<Mutex<BTreeMap<String, ManagedChildListener>>>,
}
impl StatusUiManager for Manager {
    fn list(&self, session: &str) -> Vec<TaskRecord> {
        self.records
            .lock()
            .expect("records")
            .iter()
            .filter(|record| record.parent_session_id == session)
            .cloned()
            .collect()
    }
    fn has_background_surface(&self) -> bool {
        self.background
    }
    fn was_background(&self, _: &str) -> bool {
        self.background
    }
    fn subscribe_child(&self, id: &str, listener: ManagedChildListener) -> Option<Unsubscribe> {
        self.listeners
            .lock()
            .expect("listeners")
            .insert(id.into(), listener);
        let listeners = self.listeners.clone();
        let id = id.to_owned();
        Some(Box::new(move || {
            listeners.lock().expect("listeners").remove(&id);
        }))
    }
}
fn fixture(
    background: bool,
    mode: ExtensionMode,
) -> (
    Arc<TaskStatusUi>,
    Arc<Timers>,
    Arc<support::Ui>,
    Arc<Manager>,
) {
    let record = create_task_record(
        TaskRecordInput {
            parent_session_id: "session".into(),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    let manager = Arc::new(Manager {
        records: Mutex::new(vec![record]),
        background,
        listeners: Arc::new(Mutex::new(BTreeMap::new())),
    });
    let ui = Arc::new(support::Ui::default());
    let mut context = support::context();
    context.ui = ui.clone();
    context.mode = mode;
    let mut runtime = TaskRuntimeContext::new("/tmp".into());
    runtime.capture_from(&context);
    let timers = Arc::new(Timers::default());
    (
        TaskStatusUi::new(
            manager.clone(),
            Arc::new(Mutex::new(runtime)),
            timers.clone(),
            Arc::new(|| 1000),
            Arc::new(|| Some(80)),
        ),
        timers,
        ui,
        manager,
    )
}
fn footer(ui: &support::Ui) -> Option<String> {
    ui.statuses
        .lock()
        .expect("statuses")
        .get("omo-task")
        .cloned()
}
fn footer_status(ui: &support::Ui) -> Option<BackgroundTaskStatus> {
    footer(ui).and_then(|text| serde_json::from_str(&text).ok())
}
#[test]
fn static_status_counts_live_task_without_widget_or_timer() {
    let (status, timers, ui, _) = fixture(false, ExtensionMode::Tui);
    status.sync_now();
    assert_eq!(timers.count(), 0);
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 1,
            queued: 1,
            ..Default::default()
        })
    );
    assert!(
        ui.widgets
            .lock()
            .expect("widgets")
            .iter()
            .all(|widget| widget.0.is_none())
    );
}
#[test]
fn count_is_scoped_to_the_session_and_reports_failures() {
    let (status, timers, ui, manager) = fixture(false, ExtensionMode::Tui);
    {
        let mut records = manager.records.lock().expect("records");
        let mut second = records[0].clone();
        second.task_id = "st_second".into();
        records.push(second);
        let mut failed = records[0].clone();
        failed.task_id = "st_failed".into();
        failed.status = TaskStatus::Error;
        records.push(failed);
        let mut foreign = records[0].clone();
        foreign.parent_session_id = "foreign".into();
        records.push(foreign);
    }
    status.sync_now();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 3,
            queued: 2,
            failed: 1,
            ..Default::default()
        })
    );
    assert_eq!(timers.count(), 0);
}
#[test]
fn failures_without_live_tasks_name_the_subject() {
    let (status, _timers, ui, manager) = fixture(false, ExtensionMode::Tui);
    manager.records.lock().expect("records")[0].status = TaskStatus::Error;
    status.sync_now();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 1,
            failed: 1,
            ..Default::default()
        })
    );
}
#[test]
fn rpc_mode_does_not_publish_status() {
    let (status, timers, ui, _) = fixture(true, ExtensionMode::Rpc);
    status.sync_now();
    assert_eq!(timers.count(), 0);
    assert!(ui.statuses.lock().expect("statuses").is_empty());
    assert!(ui.widgets.lock().expect("widgets").is_empty());
}
#[test]
fn background_surface_counts_solo_and_process_members() {
    struct Spend;
    impl StatusUiManager for Spend {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            ["st_solo", "st_member"]
                .into_iter()
                .map(|id| {
                    let mut record = create_task_record(
                        TaskRecordInput {
                            parent_session_id: "session".into(),
                            ..Default::default()
                        },
                        Some(1),
                    )
                    .expect("record");
                    record.task_id = id.into();
                    if id == "st_member" {
                        record.execution_mode = "process".into();
                        record.pid = Some(4242);
                    }
                    record
                })
                .collect()
        }
        fn has_background_surface(&self) -> bool {
            true
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
    }
    let ui = Arc::new(support::Ui::default());
    let mut context = support::context();
    context.ui = ui.clone();
    context.mode = ExtensionMode::Tui;
    let mut runtime = TaskRuntimeContext::new("/tmp".into());
    runtime.capture_from(&context);
    let timers = Arc::new(Timers::default());
    let status = TaskStatusUi::new(
        Arc::new(Spend),
        Arc::new(Mutex::new(runtime)),
        timers.clone(),
        Arc::new(|| 1000),
        Arc::new(|| None),
    );
    status.sync_now();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 2,
            queued: 2,
            ..Default::default()
        })
    );
    status.dispose();
    assert_eq!(timers.count(), 0);
}
#[test]
fn uncaptured_runtime_never_queries_manager() {
    struct Unavailable;
    impl StatusUiManager for Unavailable {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            panic!("uncaptured runtime must not query tasks")
        }
    }
    let timers = Arc::new(Timers::default());
    let status = TaskStatusUi::new(
        Arc::new(Unavailable),
        Arc::new(Mutex::new(TaskRuntimeContext::new("/tmp".into()))),
        timers.clone(),
        Arc::new(|| 1000),
        Arc::new(|| Some(80)),
    );
    status.sync_now();
    assert_eq!(timers.count(), 0);
    status.dispose();
}
#[test]
fn non_background_tasks_are_left_out_on_the_background_surface() {
    let (status, timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    struct Foreground(Arc<Manager>);
    impl StatusUiManager for Foreground {
        fn list(&self, session: &str) -> Vec<TaskRecord> {
            self.0.list(session)
        }
        fn has_background_surface(&self) -> bool {
            true
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
    }
    let status = TaskStatusUi::new(
        Arc::new(Foreground(manager)),
        status.runtime.clone(),
        timers.clone(),
        Arc::new(|| 1000),
        Arc::new(|| Some(120)),
    );
    status.sync_now();
    assert_eq!(footer(&ui), None);
    status.dispose();
    assert_eq!(timers.count(), 0);
}
#[test]
fn dag_owned_background_tasks_stay_out_of_the_task_count() {
    let (status, _timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    {
        let mut records = manager.records.lock().expect("records");
        let mut node = records[0].clone();
        node.task_id = "st_dag_node".into();
        node.owner = Some(senpi_task::shared::DagTaskOwner {
            kind: senpi_task::shared::DagOwnerKind::Dag,
            run_id: "dag_run".into(),
            node_id: "a".into(),
            fingerprint: "fp".into(),
        });
        records.push(node);
    }
    status.sync_now();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 1,
            queued: 1,
            ..Default::default()
        })
    );
}
#[test]
fn terminal_set_clears_status() {
    let (status, timers, ui, manager) = fixture(false, ExtensionMode::Tui);
    status.sync_now();
    assert!(footer(&ui).is_some());
    manager.records.lock().expect("records")[0].status = TaskStatus::Completed;
    status.sync_now();
    assert_eq!(timers.count(), 0);
    assert_eq!(footer(&ui), None);
}
/// #12160: a finished team member never keeps the task surface alive, resident handle or not: the
/// footer clears, no widget content is published and no refresh timer runs.
#[test]
fn a_completed_team_member_leaves_the_background_surface() {
    let (status, timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    {
        let mut records = manager.records.lock().expect("records");
        records[0].name = Some("team:12345678-1234-1234-1234-123456789abc:researcher".into());
        records[0].task_summary = Some("settled researcher".into());
        records[0].status = TaskStatus::Completed;
    }
    status.sync_now();
    assert_eq!(timers.count(), 0);
    assert_eq!(footer(&ui), None);
    assert!(
        ui.widgets
            .lock()
            .expect("widgets")
            .iter()
            .all(|widget| widget.0.is_none())
    );
}
#[test]
fn repeated_schedule_coalesces_to_one_render() {
    let (status, timers, ui, _) = fixture(false, ExtensionMode::Tui);
    for _ in 0..3 {
        status.schedule_sync();
    }
    assert_eq!(timers.count(), 1);
    assert_eq!(footer(&ui), None);
    timers.fire();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 1,
            queued: 1,
            ..Default::default()
        })
    );
    assert_eq!(ui.widgets.lock().expect("widgets").len(), 1);
    assert_eq!(timers.count(), 0);
}
#[test]
fn subscribes_before_debounce_and_dispose_removes_listener_and_timer() {
    let (status, timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    status.schedule_sync();
    assert_eq!(manager.listeners.lock().expect("listeners").len(), 1);
    assert_eq!(timers.count(), 1);
    status.dispose();
    assert_eq!(timers.count(), 0);
    assert!(manager.listeners.lock().expect("listeners").is_empty());
    timers.fire();
    assert_eq!(footer(&ui), None);
}
#[test]
fn live_refresh_reuses_existing_timer_and_stops_when_terminal() {
    let (status, timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    status.sync_now();
    assert_eq!(timers.count(), 1);
    status.schedule_sync();
    assert_eq!(timers.count(), 1);
    manager.records.lock().expect("records")[0].status = TaskStatus::Completed;
    status.schedule_sync();
    timers.fire();
    assert_eq!(timers.count(), 0);
    assert_eq!(footer(&ui), None);
    assert!(manager.listeners.lock().expect("listeners").is_empty());
}
#[test]
fn child_activity_refreshes_the_count_and_lost_child_shows_failed() {
    let (status, timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    {
        let mut records = manager.records.lock().expect("records");
        records[0].task_id = "st_first".into();
        let mut second = records[0].clone();
        second.task_id = "st_second".into();
        records.push(second);
    }
    status.schedule_sync();
    let listeners = manager.listeners.lock().expect("listeners").clone();
    timers.fire();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 2,
            queued: 2,
            ..Default::default()
        })
    );
    manager.records.lock().expect("records")[1].status = TaskStatus::Lost;
    listeners["st_first"](&senpi_task::shared::ManagedChildEvent {
        event_type: "tool_execution_start".into(),
        tool_name: Some("read".into()),
        args: Some(serde_json::json!({"path":"first.rs"})),
        ..Default::default()
    });
    timers.fire();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 2,
            queued: 1,
            failed: 1,
            ..Default::default()
        })
    );
    status.dispose();
    assert_eq!(timers.count(), 0);
    assert!(manager.listeners.lock().expect("listeners").is_empty());
}
#[test]
fn running_and_paused_and_suspended_tasks_have_distinct_semantics() {
    let (status, _timers, ui, manager) = fixture(true, ExtensionMode::Tui);
    {
        let mut records = manager.records.lock().expect("records");
        records[0].status = TaskStatus::Running;
        let mut paused = records[0].clone();
        paused.task_id = "st_paused".into();
        paused.status = TaskStatus::Paused;
        records.push(paused);
        let mut suspended = records[0].clone();
        suspended.task_id = "st_suspended".into();
        suspended.residency_state = senpi_task::state::ResidencyState::PersistedOnly;
        records.push(suspended);
    }
    status.sync_now();
    assert_eq!(
        footer_status(&ui),
        Some(BackgroundTaskStatus {
            total: 3,
            running: 1,
            paused: 2,
            ..Default::default()
        })
    );
}

#[test]
fn child_activity_coalesces_record_scans_before_the_next_paint() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Counting {
        records: Mutex<Vec<TaskRecord>>,
        listeners: Arc<Mutex<BTreeMap<String, ManagedChildListener>>>,
        lists: AtomicUsize,
    }
    impl StatusUiManager for Counting {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            self.records.lock().expect("records").clone()
        }
        fn has_background_surface(&self) -> bool {
            true
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn subscribe_child(&self, id: &str, listener: ManagedChildListener) -> Option<Unsubscribe> {
            self.listeners
                .lock()
                .expect("listeners")
                .insert(id.into(), listener);
            let listeners = self.listeners.clone();
            let id = id.to_owned();
            Some(Box::new(move || {
                listeners.lock().expect("listeners").remove(&id);
            }))
        }
    }
    let mut first = create_task_record(
        TaskRecordInput {
            parent_session_id: "session".into(),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    first.task_id = "st_background".into();
    first.status = TaskStatus::Running;
    first.notify_on_terminal = true;
    let manager = Arc::new(Counting {
        records: Mutex::new(vec![first]),
        listeners: Arc::new(Mutex::new(BTreeMap::new())),
        lists: AtomicUsize::new(0),
    });
    let ui = Arc::new(support::Ui::default());
    let mut context = support::context();
    context.ui = ui.clone();
    context.mode = ExtensionMode::Tui;
    let mut runtime = TaskRuntimeContext::new("/tmp".into());
    runtime.capture_from(&context);
    let timers = Arc::new(Timers::default());
    let status = TaskStatusUi::new(
        manager.clone(),
        Arc::new(Mutex::new(runtime)),
        timers.clone(),
        Arc::new(|| 1000),
        Arc::new(|| Some(80)),
    );

    status.schedule_sync();
    assert!(
        manager
            .listeners
            .lock()
            .expect("listeners")
            .contains_key("st_background")
    );
    assert_eq!(manager.lists.load(Ordering::SeqCst), 1);
    assert_eq!(timers.count(), 1);

    let listener = manager.listeners.lock().expect("listeners")["st_background"].clone();
    for _ in 0..32 {
        listener(&senpi_task::shared::ManagedChildEvent {
            event_type: "tool_execution_end".into(),
            ..Default::default()
        });
    }
    // A burst of child activity coalesces into the pending paint: no store scan, one timer.
    assert_eq!(manager.lists.load(Ordering::SeqCst), 1);
    assert_eq!(timers.count(), 1);

    timers.fire();
    assert_eq!(manager.lists.load(Ordering::SeqCst), 2);
    assert_eq!(footer_status(&ui).map(|status| status.running), Some(1));

    // Activity during the live repaint's frame adds no store scan either.
    for _ in 0..32 {
        listener(&senpi_task::shared::ManagedChildEvent {
            event_type: "tool_execution_end".into(),
            ..Default::default()
        });
    }
    assert_eq!(manager.lists.load(Ordering::SeqCst), 2);
    assert_eq!(timers.count(), 1);
    status.dispose();
}

#[test]
fn subscription_does_not_reenter_when_a_child_replays_activity_synchronously() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Replaying {
        record: TaskRecord,
        subscriptions: AtomicUsize,
        lists: AtomicUsize,
    }
    impl StatusUiManager for Replaying {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            vec![self.record.clone()]
        }
        fn has_background_surface(&self) -> bool {
            true
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn subscribe_child(&self, _: &str, listener: ManagedChildListener) -> Option<Unsubscribe> {
            if self.subscriptions.fetch_add(1, Ordering::SeqCst) == 0 {
                listener(&senpi_task::shared::ManagedChildEvent {
                    event_type: "tool_execution_end".into(),
                    ..Default::default()
                });
            }
            Some(Box::new(|| {}))
        }
    }
    let mut record = create_task_record(
        TaskRecordInput {
            parent_session_id: "session".into(),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    record.task_id = "st_replay".into();
    record.status = TaskStatus::Running;
    record.notify_on_terminal = true;
    let manager = Arc::new(Replaying {
        record,
        subscriptions: AtomicUsize::new(0),
        lists: AtomicUsize::new(0),
    });
    let mut context = support::context();
    context.ui = Arc::new(support::Ui::default());
    context.mode = ExtensionMode::Tui;
    let mut runtime = TaskRuntimeContext::new("/tmp".into());
    runtime.capture_from(&context);
    let timers = Arc::new(Timers::default());
    let status = TaskStatusUi::new(
        manager.clone(),
        Arc::new(Mutex::new(runtime)),
        timers.clone(),
        Arc::new(|| 1000),
        Arc::new(|| Some(80)),
    );

    status.sync_now();
    assert_eq!(manager.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(manager.lists.load(Ordering::SeqCst), 1);
    // Only the live repaint timer remains: it superseded the paint the replayed activity queued.
    assert_eq!(timers.count(), 1);
    status.dispose();
    assert_eq!(timers.count(), 0);
}

#[test]
fn subscription_sync_reuses_a_notify_on_terminal_record_without_was_background() {
    struct Probing {
        records: Vec<TaskRecord>,
        queries: Mutex<Vec<String>>,
        subscribed: Mutex<Vec<String>>,
    }
    impl StatusUiManager for Probing {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.records.clone()
        }
        fn has_background_surface(&self) -> bool {
            true
        }
        fn was_background(&self, task: &str) -> bool {
            self.queries.lock().expect("queries").push(task.to_owned());
            task == "st_promoted"
        }
        fn subscribe_child(&self, id: &str, _: ManagedChildListener) -> Option<Unsubscribe> {
            self.subscribed
                .lock()
                .expect("subscribed")
                .push(id.to_owned());
            Some(Box::new(|| {}))
        }
    }
    let mk = |id: &str, notify: bool| {
        let mut record = create_task_record(
            TaskRecordInput {
                parent_session_id: "session".into(),
                ..Default::default()
            },
            Some(1),
        )
        .expect("record");
        record.task_id = id.into();
        record.status = TaskStatus::Running;
        record.notify_on_terminal = notify;
        record
    };
    let manager = Arc::new(Probing {
        records: vec![
            mk("st_persisted", true),
            mk("st_foreground", false),
            mk("st_promoted", false),
        ],
        queries: Mutex::new(Vec::new()),
        subscribed: Mutex::new(Vec::new()),
    });
    let mut context = support::context();
    context.ui = Arc::new(support::Ui::default());
    context.mode = ExtensionMode::Tui;
    let mut runtime = TaskRuntimeContext::new("/tmp".into());
    runtime.capture_from(&context);
    let timers = Arc::new(Timers::default());
    let status = TaskStatusUi::new(
        manager.clone(),
        Arc::new(Mutex::new(runtime)),
        timers,
        Arc::new(|| 1000),
        Arc::new(|| Some(80)),
    );

    // schedule_sync refreshes and syncs subscriptions synchronously; the paint timer never fires
    // here, so every was_background call counted belongs to subscription sync.
    status.schedule_sync();
    assert_eq!(
        *manager.queries.lock().expect("queries"),
        ["st_foreground", "st_promoted"]
    );
    assert_eq!(
        *manager.subscribed.lock().expect("subscribed"),
        ["st_persisted", "st_promoted"]
    );
    status.dispose();
}
