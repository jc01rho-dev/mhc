use maho_omo_task::{
    runtime_context::TaskRuntimeContext, session_transition_bridge::SessionTransitionBridge,
};
use senpi_task::completion::CompletionNotifier;
use senpi_task::{
    completion::{
        CompletionNotifierDeps, CompletionRequest, FlushResult, ParentNotifier,
        ParentNotifierMessage, ParentState, TransitionReason, create_completion_notifier,
    },
    host::HostError,
    state::{TaskRecordInput, TaskStatus, create_task_record},
    store::{StateDirConfig, TaskRecordStore},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
struct Parent(Arc<AtomicUsize>);
impl ParentNotifier for Parent {
    fn enqueue_with_callbacks(
        &self,
        _: &ParentNotifierMessage,
        callbacks: senpi_task::completion::DeliveryCallbacks,
    ) -> Result<(), HostError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        callbacks.delivered();
        Ok(())
    }
}
struct Held {
    _root: tempfile::TempDir,
    store: TaskRecordStore,
    record: senpi_task::state::TaskRecord,
    delivered: Arc<AtomicUsize>,
    notifier: CompletionNotifier,
    runtime: Arc<Mutex<TaskRuntimeContext>>,
    bridge: SessionTransitionBridge,
}
fn held() -> Held {
    let root = tempfile::tempdir().expect("root");
    let store = TaskRecordStore::new(&StateDirConfig {
        project_dir: root.path().into(),
        task_state_dir: None,
    });
    let mut record = create_task_record(
        TaskRecordInput {
            parent_session_id: "session-a".into(),
            root_session_id: "session-a".into(),
            ..Default::default()
        },
        Some(1),
    )
    .expect("record");
    record.status = TaskStatus::Completed;
    record.final_response = Some("done".into());
    store.save(&record).expect("save");
    let delivered = Arc::new(AtomicUsize::new(0));
    let notifier = create_completion_notifier(CompletionNotifierDeps::new(
        Arc::new(Parent(delivered.clone())),
        Arc::new(store.clone()),
    ));
    let runtime = Arc::new(Mutex::new(TaskRuntimeContext::new(root.path().into())));
    let bridge = SessionTransitionBridge::new(runtime.clone(), notifier.clone());
    Held {
        _root: root,
        store,
        record,
        delivered,
        notifier,
        runtime,
        bridge,
    }
}
impl Held {
    fn buffer_completion(&self) {
        self.notifier
            .notify_terminal(&CompletionRequest {
                record: self.record.clone(),
                parent_state: self.runtime.lock().expect("runtime").parent_state(),
                run_in_background: true,
                tokens: None,
            })
            .expect("buffer");
    }
    fn state(&self) -> ParentState {
        self.runtime.lock().expect("runtime").parent_state()
    }
    fn epoch(&self) -> i64 {
        self.store
            .load(&self.record.task_id)
            .expect("load")
            .expect("record")
            .notification
            .notified_epoch
    }
}

// The engine closes an announced switch that left this session open with session_switch_failed (omo 9c750b2ab5).
#[test]
fn a_refused_switch_delivers_the_held_completion() {
    let mut f = held();
    f.bridge.on_before_switch(Some("session-a"));
    f.buffer_completion();
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(
        failure.flush.expect("release"),
        Some(FlushResult::Flushed(1))
    );
    assert!(failure.restored);
    assert_eq!(f.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn a_failed_switch_leaves_a_running_compaction_holding_the_buffer() {
    let mut f = held();
    f.bridge.on_before_compact(Some("session-a"));
    f.buffer_completion();
    f.bridge.on_before_switch(Some("session-a"));
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(failure.flush.expect("refused"), None);
    assert!(failure.restored);
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(f.state(), ParentState::Compacting);
    assert_eq!(
        f.bridge
            .on_compact(Some("session-a"))
            .expect("compaction end"),
        Some(FlushResult::Flushed(1))
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn a_compaction_ending_before_a_refused_switch_delivers_only_when_the_switch_fails() {
    let mut f = held();
    f.bridge.on_before_compact(Some("session-a"));
    f.buffer_completion();
    f.bridge.on_before_switch(Some("session-a"));
    assert_eq!(
        f.bridge.on_compact(Some("session-a")).expect("compact end"),
        None
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(f.state(), ParentState::SessionSwitching);
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(
        failure.flush.expect("refused"),
        Some(FlushResult::Flushed(1))
    );
    assert!(failure.restored);
    assert_eq!(f.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn a_failed_switch_with_none_pending_restores_nothing() {
    let mut f = held();
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(failure.flush.expect("ignored"), None);
    assert!(!failure.restored);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn a_failed_switch_after_shutdown_keeps_the_session_closed() {
    let mut f = held();
    f.bridge.on_before_switch(Some("session-a"));
    f.bridge.on_shutdown(Some("session-a"));
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(failure.flush.expect("refused"), None);
    assert!(!failure.restored);
    assert_eq!(f.state(), ParentState::SessionShutdown);
}

#[test]
fn a_failed_switch_during_a_compaction_restores_the_session_and_keeps_the_buffer() {
    let mut f = held();
    f.bridge.on_before_compact(Some("session-a"));
    f.bridge.on_before_switch(Some("session-a"));
    f.buffer_completion();
    let failure = f.bridge.on_switch_failed(Some("session-a"));
    assert_eq!(failure.flush.expect("refused"), None);
    assert!(failure.restored);
    assert_eq!(f.state(), ParentState::Compacting);
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
}

#[test]
fn a_transition_without_a_session_keeps_the_buffered_session() {
    let mut f = held();
    f.bridge.on_before_switch(Some("session-a"));
    f.buffer_completion();
    f.bridge.on_before_compact(None);
    assert_eq!(
        f.bridge
            .on_switch_failed(Some("session-a"))
            .flush
            .expect("release"),
        None
    );
    assert_eq!(
        f.bridge.on_compact(Some("session-a")).expect("compact end"),
        Some(FlushResult::Flushed(1))
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn two_announced_switches_both_failing_keep_the_buffer_until_the_compaction_ends() {
    let mut f = held();
    f.bridge.on_before_compact(Some("session-a"));
    f.buffer_completion();
    f.bridge.on_before_switch(Some("session-a"));
    f.bridge.on_before_switch(Some("session-a"));
    assert_eq!(
        f.bridge
            .on_switch_failed(Some("session-a"))
            .flush
            .expect("first"),
        None
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(f.state(), ParentState::SessionSwitching);
    assert_eq!(
        f.bridge
            .on_switch_failed(Some("session-a"))
            .flush
            .expect("second"),
        None
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(f.state(), ParentState::Compacting);
    assert_eq!(
        f.bridge.on_compact(Some("session-a")).expect("compact end"),
        Some(FlushResult::Flushed(1))
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn a_new_session_taking_over_during_a_compaction_drops_the_old_completion() {
    let mut f = held();
    f.bridge.on_before_compact(Some("session-a"));
    f.buffer_completion();
    f.bridge.on_before_switch(Some("session-a"));
    f.bridge.on_shutdown(Some("session-a"));
    assert_eq!(
        f.bridge
            .on_session_start(Some("session-b"))
            .expect("new session"),
        Some(FlushResult::Dropped(1))
    );
    assert_eq!(f.delivered.load(Ordering::SeqCst), 0);
    assert_eq!(f.epoch(), -1);
    assert_eq!(f.state(), ParentState::Idle);
}

#[test]
fn buffered_completion_flushes_only_to_same_session() {
    for (reason, replacement, expected_count) in [
        (TransitionReason::SessionSwitching, "session-a", 1),
        (TransitionReason::SessionSwitching, "session-b", 0),
        (TransitionReason::Compacting, "session-a", 1),
    ] {
        let root = tempfile::tempdir().expect("root");
        let store = TaskRecordStore::new(&StateDirConfig {
            project_dir: root.path().into(),
            task_state_dir: None,
        });
        let mut record = create_task_record(
            TaskRecordInput {
                parent_session_id: "session-a".into(),
                root_session_id: "session-a".into(),
                ..Default::default()
            },
            Some(1),
        )
        .expect("record");
        record.status = TaskStatus::Completed;
        record.final_response = Some("done".into());
        store.save(&record).expect("save");
        let delivered = Arc::new(AtomicUsize::new(0));
        let notifier = create_completion_notifier(CompletionNotifierDeps::new(
            Arc::new(Parent(delivered.clone())),
            Arc::new(store.clone()),
        ));
        let runtime = Arc::new(Mutex::new(TaskRuntimeContext::new(root.path().into())));
        let mut bridge = SessionTransitionBridge::new(runtime.clone(), notifier.clone());
        bridge.mark(reason, Some("session-a"));
        notifier
            .notify_terminal(&CompletionRequest {
                record: record.clone(),
                parent_state: runtime.lock().expect("runtime").parent_state(),
                run_in_background: true,
                tokens: None,
            })
            .expect("buffer");
        assert_eq!(delivered.load(Ordering::SeqCst), 0);
        let result = bridge.resolve(Some(replacement)).expect("resolve");
        assert_eq!(
            result,
            Some(if expected_count == 1 {
                FlushResult::Flushed(1)
            } else {
                FlushResult::Dropped(1)
            })
        );
        assert_eq!(delivered.load(Ordering::SeqCst), expected_count);
        assert_eq!(
            runtime.lock().expect("runtime").parent_state(),
            ParentState::Idle
        );
        assert_eq!(
            store
                .load(&record.task_id)
                .expect("load")
                .expect("record")
                .notification
                .notified_epoch,
            if expected_count == 1 { 0 } else { -1 }
        );
    }
}
#[test]
fn transition_marking_preserves_reason_and_empty_release_is_idempotent() {
    let root = tempfile::tempdir().expect("root");
    let store = TaskRecordStore::new(&StateDirConfig {
        project_dir: root.path().into(),
        task_state_dir: None,
    });
    let notifier = create_completion_notifier(CompletionNotifierDeps::new(
        Arc::new(Parent(Arc::new(AtomicUsize::new(0)))),
        Arc::new(store),
    ));
    let runtime = Arc::new(Mutex::new(TaskRuntimeContext::new(root.path().into())));
    let mut bridge = SessionTransitionBridge::new(runtime.clone(), notifier);
    for (reason, state) in [
        (TransitionReason::Compacting, ParentState::Compacting),
        (
            TransitionReason::SessionSwitching,
            ParentState::SessionSwitching,
        ),
        (
            TransitionReason::SessionShutdown,
            ParentState::SessionShutdown,
        ),
    ] {
        bridge.mark(reason, Some("session"));
        assert_eq!(runtime.lock().expect("runtime").parent_state(), state);
        assert_eq!(
            bridge.resolve(Some("session")).expect("release"),
            Some(FlushResult::Empty)
        );
        assert_eq!(bridge.resolve(Some("session")).expect("repeat"), None);
    }
}
