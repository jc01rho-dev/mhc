use maho_ext_api::EventBus;
use maho_omo_task::resumption_channel_emitter::{
    QueuedResumptionChannelEmitter, RESUMPTION_CHANNEL_STATE_EVENT, ResumptionChannelManager,
};
use senpi_task::state::{TaskRecord, TaskRecordInput, create_task_record};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
#[tokio::test]
async fn owned_worker_delivers_changed_count_and_suppresses_unchanged_snapshot() {
    use maho_omo_task::resumption_channel_emitter::OwnedResumptionChannels;
    struct Records(Mutex<Vec<TaskRecord>>);
    impl ResumptionChannelManager for Records {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.0.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            panic!("background must short-circuit ownership")
        }
    }
    let record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    let manager = Arc::new(Records(Mutex::new(vec![record.clone()])));
    let events = EventBus::default();
    let (emitted, received) = std::sync::mpsc::channel();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| {
            emitted.send(event.clone()).expect("event receiver");
        }),
    );
    let owner =
        OwnedResumptionChannels::new(events, manager.clone(), Arc::new(|| Some("session".into())))
            .expect("owner");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("startup deadline")
    .expect("startup");
    let first = received
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("startup event");
    assert_eq!(first["activeCount"], 1);
    assert_eq!(first["channels"][0]["id"], record.task_id);
    owner.emit_if_changed();
    // The awaited startup queues behind the synchronous change callback, serving
    // as an exact completion barrier rather than a scheduler delay.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("unchanged barrier deadline")
    .expect("unchanged barrier");
    assert_eq!(
        received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("barrier event")["activeCount"],
        1
    );
    assert!(
        matches!(
            received.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        "unchanged callback must not publish"
    );
    manager.0.lock().expect("records")[0].status = senpi_task::state::TaskStatus::Completed;
    owner.emit_if_changed();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("terminal barrier deadline")
    .expect("terminal barrier");
    for _ in 0..2 {
        assert_eq!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("terminal event")["activeCount"],
            0
        );
    }
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    owner.dispose();
    assert_eq!(
        received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("disposal clear")["activeCount"],
        0
    );
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(subscription);
}
struct Manager {
    record: TaskRecord,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<bool>>>,
    calls: AtomicUsize,
}
impl ResumptionChannelManager for Manager {
    fn list(&self, _: &str) -> Vec<TaskRecord> {
        vec![self.record.clone()]
    }
    fn was_background(&self, _: &str) -> bool {
        false
    }
    fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
        panic!("async ownership must be awaited")
    }
    fn resolve_owned_team_member<'a>(
        &'a self,
        _: &'a TaskRecord,
        _: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let entered = self.entered.lock().expect("entered").take();
        let release = self.release.lock().expect("release").take();
        Box::pin(async move {
            if let Some(entered) = entered {
                entered.send(()).expect("observer");
            }
            match release {
                Some(release) => release.await.expect("ownership release"),
                None => true,
            }
        })
    }
}
#[tokio::test]
async fn shutdown_queues_after_pending_ownership_and_suppresses_changed_snapshot() {
    let (entered, mut observing) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let manager = Arc::new(Manager {
        record: create_task_record(TaskRecordInput::default(), Some(1)).expect("record"),
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(Some(released)),
        calls: AtomicUsize::new(0),
    });
    let events = EventBus::default();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );
    let mut start = emitter.emit_session_start();
    std::future::poll_fn(|context| {
        assert!(start.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    observing
        .try_recv()
        .expect("ownership entered before shutdown");
    let mut changed = emitter.emit_if_changed();
    let mut shutdown = emitter.emit_shutdown();
    release.send(true).expect("release");
    std::future::poll_fn(|context| {
        assert!(start.as_mut().poll(context).is_ready());
        assert!(changed.as_mut().poll(context).is_ready());
        assert!(shutdown.as_mut().poll(context).is_ready());
        std::task::Poll::Ready(())
    })
    .await;
    let values = values.lock().expect("events");
    assert_eq!(values.len(), 2);
    assert_eq!(values[0]["activeCount"], 1);
    assert_eq!(values[1]["activeCount"], 0);
    assert_eq!(manager.calls.load(Ordering::SeqCst), 1);
    drop(subscription);
}
#[tokio::test]
async fn dropped_queued_operation_does_not_block_following_shutdown() {
    let (entered, _) = tokio::sync::oneshot::channel();
    let (_, released) = tokio::sync::oneshot::channel();
    let manager = Arc::new(Manager {
        record: create_task_record(TaskRecordInput::default(), Some(1)).expect("record"),
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(Some(released)),
        calls: AtomicUsize::new(0),
    });
    let emitter = QueuedResumptionChannelEmitter::new(
        EventBus::default(),
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );
    let start = emitter.emit_session_start();
    let mut shutdown = emitter.emit_shutdown();
    drop(start);
    std::future::poll_fn(|context| {
        assert!(shutdown.as_mut().poll(context).is_ready());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(manager.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn owned_worker_disposal_cancels_pending_resolution_and_joins_before_clear_returns() {
    use maho_omo_task::resumption_channel_emitter::OwnedResumptionChannels;
    struct Held {
        record: TaskRecord,
        entered: std::sync::mpsc::Sender<()>,
    }
    impl ResumptionChannelManager for Held {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            vec![self.record.clone()]
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            panic!("await ownership")
        }
        fn resolve_owned_team_member<'a>(
            &'a self,
            _: &'a TaskRecord,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            Box::pin(async move {
                self.entered.send(()).expect("entered");
                std::future::pending().await
            })
        }
    }
    let (entered, observing) = std::sync::mpsc::channel();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let events = EventBus::default();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let owner = OwnedResumptionChannels::new(
        events,
        Arc::new(Held {
            record: create_task_record(TaskRecordInput::default(), Some(1)).expect("record"),
            entered,
        }),
        Arc::new(|| Some("session".into())),
    )
    .expect("owner");
    let mut start = Box::pin(owner.emit_session_start());
    std::future::poll_fn(|context| {
        assert!(start.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    observing
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("worker ownership resolution");
    owner.dispose();
    assert_eq!(
        values.lock().expect("events").as_slice(),
        &[
            serde_json::json!({"source":"senpi-task","kind":"children","activeCount":0,"items":[],"channels":[],"stalled":[],"silent":[]})
        ]
    );
    std::future::poll_fn(|context| {
        assert!(matches!(
            start.as_mut().poll(context),
            std::task::Poll::Ready(Err(_))
        ));
        std::task::Poll::Ready(())
    })
    .await;
    drop(start);
    drop(owner);
    drop(subscription);
}

#[tokio::test]
async fn late_listener_request_delivers_active_count_without_children_changing() {
    use maho_omo_task::resumption_channel_emitter::{
        OwnedResumptionChannels, RESUMPTION_CHANNEL_STATE_REQUEST_EVENT,
    };
    struct Records(Mutex<Vec<TaskRecord>>);
    impl ResumptionChannelManager for Records {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.0.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            panic!("background must short-circuit ownership")
        }
    }
    let record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    let manager = Arc::new(Records(Mutex::new(vec![record.clone()])));
    let events = EventBus::default();
    let owner = OwnedResumptionChannels::new(
        events.clone(),
        manager.clone(),
        Arc::new(|| Some("session".into())),
    )
    .expect("owner");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("startup deadline")
    .expect("startup");

    let (emitted, received) = std::sync::mpsc::channel();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| {
            emitted.send(event.clone()).expect("event receiver");
        }),
    );
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    owner.emit_if_changed();
    events.emit(
        RESUMPTION_CHANNEL_STATE_REQUEST_EVENT,
        &serde_json::json!({}),
    );
    let snapshot = received
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("snapshot after request");
    assert_eq!(snapshot["source"], "senpi-task");
    assert_eq!(snapshot["activeCount"], 1);
    assert_eq!(snapshot["channels"][0]["id"], record.task_id);
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    owner.dispose();
    assert_eq!(
        received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("disposal clear")["activeCount"],
        0
    );
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(subscription);
}

#[tokio::test]
async fn worker_continues_after_manager_list_panic_and_delivers_later_state_request() {
    use maho_omo_task::resumption_channel_emitter::{
        OwnedResumptionChannels, RESUMPTION_CHANNEL_STATE_REQUEST_EVENT,
    };
    struct PanickingManager {
        record: TaskRecord,
        calls: AtomicUsize,
    }
    impl ResumptionChannelManager for PanickingManager {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("manager list panic on first call");
            }
            vec![self.record.clone()]
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            panic!("background must short-circuit ownership")
        }
    }
    let record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    let manager = Arc::new(PanickingManager {
        record: record.clone(),
        calls: AtomicUsize::new(0),
    });
    let events = EventBus::default();
    let owner = OwnedResumptionChannels::new(
        events.clone(),
        manager.clone(),
        Arc::new(|| Some("session".into())),
    )
    .expect("owner");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.emit_session_start(),
    )
    .await
    .expect("startup deadline")
    .expect("startup");

    let (emitted, received) = std::sync::mpsc::channel();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| {
            emitted.send(event.clone()).expect("event receiver");
        }),
    );
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    events.emit(
        RESUMPTION_CHANNEL_STATE_REQUEST_EVENT,
        &serde_json::json!({}),
    );
    let snapshot = received
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("snapshot after request");
    assert_eq!(snapshot["source"], "senpi-task");
    assert_eq!(snapshot["activeCount"], 1);
    assert_eq!(snapshot["channels"][0]["id"], record.task_id);
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    owner.dispose();
    assert_eq!(
        received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("disposal clear")["activeCount"],
        0
    );
    assert!(matches!(
        received.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    assert_eq!(manager.calls.load(Ordering::SeqCst), 2);
    drop(subscription);
}

#[tokio::test]
async fn burst_of_emit_if_changed_reuses_the_queued_refresh_and_scans_once() {
    struct Counting {
        record: Mutex<TaskRecord>,
        lists: AtomicUsize,
    }
    impl ResumptionChannelManager for Counting {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            vec![self.record.lock().expect("record").clone()]
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            true
        }
    }
    let manager = Arc::new(Counting {
        record: Mutex::new(
            create_task_record(TaskRecordInput::default(), Some(1)).expect("record"),
        ),
        lists: AtomicUsize::new(0),
    });
    let events = EventBus::default();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );
    emitter.emit_session_start().await;
    values.lock().expect("events").clear();
    manager.lists.store(0, Ordering::SeqCst);

    // A burst of store mutations before any refresh runs builds exactly one snapshot.
    let mut burst: Vec<_> = (0..32).map(|_| emitter.emit_if_changed()).collect();
    std::future::poll_fn(|context| {
        let mut all = true;
        for future in &mut burst {
            if future.as_mut().poll(context).is_pending() {
                all = false;
            }
        }
        if all {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    assert_eq!(manager.lists.load(Ordering::SeqCst), 1);
    assert!(values.lock().expect("events").is_empty());
    drop(subscription);
}

#[tokio::test]
async fn mutation_during_an_in_flight_refresh_schedules_one_trailing_snapshot() {
    struct Waiting {
        record: Mutex<TaskRecord>,
        lists: AtomicUsize,
        armed: AtomicUsize,
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    impl ResumptionChannelManager for Waiting {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            vec![self.record.lock().expect("record").clone()]
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            panic!("async ownership must be awaited")
        }
        fn resolve_owned_team_member<'a>(
            &'a self,
            _: &'a TaskRecord,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            if self.armed.load(Ordering::SeqCst) == 0 {
                return Box::pin(async { true });
            }
            let started = self.started.lock().expect("started").take();
            let release = self.release.lock().expect("release").take();
            Box::pin(async move {
                if let Some(started) = started {
                    let _ = started.send(());
                }
                if let Some(release) = release {
                    let _ = release.await;
                }
                true
            })
        }
    }
    let manager = Arc::new(Waiting {
        record: Mutex::new(
            create_task_record(TaskRecordInput::default(), Some(1)).expect("record"),
        ),
        lists: AtomicUsize::new(0),
        armed: AtomicUsize::new(0),
        started: Mutex::new(None),
        release: Mutex::new(None),
    });
    let events = EventBus::default();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );
    emitter.emit_session_start().await;
    values.lock().expect("events").clear();
    manager.lists.store(0, Ordering::SeqCst);

    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
    *manager.started.lock().expect("started") = Some(started_sender);
    *manager.release.lock().expect("release") = Some(release_receiver);
    manager.armed.store(1, Ordering::SeqCst);
    let mut first = emitter.emit_if_changed();
    std::future::poll_fn(|context| {
        assert!(first.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), started_receiver)
        .await
        .expect("ownership entered")
        .expect("ownership sender");
    manager.record.lock().expect("record").status = senpi_task::state::TaskStatus::Completed;
    let mut trailing = emitter.emit_if_changed();
    let _ = release_sender.send(());
    let mut first_done = false;
    let mut trailing_done = false;
    std::future::poll_fn(|context| {
        if !first_done {
            first_done = first.as_mut().poll(context).is_ready();
        }
        if !trailing_done {
            trailing_done = trailing.as_mut().poll(context).is_ready();
        }
        if first_done && trailing_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;

    assert_eq!(manager.lists.load(Ordering::SeqCst), 2);
    assert_eq!(
        *values.lock().expect("events"),
        vec![
            serde_json::json!({"source":"senpi-task","kind":"children","activeCount":0,"items":[],"channels":[],"stalled":[],"silent":[]})
        ]
    );
    drop(subscription);
}

#[tokio::test]
async fn queued_refresh_publishes_nothing_when_shutdown_is_emitted_first() {
    struct Running(Mutex<Vec<TaskRecord>>);
    impl ResumptionChannelManager for Running {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.0.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            true
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            true
        }
    }
    let record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    let manager = Arc::new(Running(Mutex::new(vec![record])));
    let events = EventBus::default();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let emitter =
        QueuedResumptionChannelEmitter::new(events, manager, Arc::new(|| Some("session".into())));
    emitter.emit_session_start().await;
    values.lock().expect("events").clear();

    let mut refresh = emitter.emit_if_changed();
    let mut shutdown = emitter.emit_shutdown();
    let mut refresh_done = false;
    let mut shutdown_done = false;
    std::future::poll_fn(|context| {
        if !refresh_done {
            refresh_done = refresh.as_mut().poll(context).is_ready();
        }
        if !shutdown_done {
            shutdown_done = shutdown.as_mut().poll(context).is_ready();
        }
        if refresh_done && shutdown_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    assert_eq!(
        *values.lock().expect("events"),
        vec![
            serde_json::json!({"source":"senpi-task","kind":"children","activeCount":0,"items":[],"channels":[],"stalled":[],"silent":[]})
        ]
    );
    drop(subscription);
}

#[tokio::test]
async fn dropping_a_queued_changed_future_releases_coalescing_for_later_changes() {
    struct Gated {
        records: Mutex<Vec<TaskRecord>>,
        lists: AtomicUsize,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        gate: Arc<tokio::sync::Semaphore>,
    }
    impl ResumptionChannelManager for Gated {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            self.records.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            true
        }
        fn resolve_owned_team_member<'a>(
            &'a self,
            _: &'a TaskRecord,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            let entered = self.entered.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                let _ = entered.send(());
                let permit = gate.acquire().await.expect("gate open");
                permit.forget();
                true
            })
        }
    }
    let first = create_task_record(TaskRecordInput::default(), Some(1)).expect("first");
    let second = create_task_record(TaskRecordInput::default(), Some(2)).expect("second");
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let manager = Arc::new(Gated {
        records: Mutex::new(vec![first]),
        lists: AtomicUsize::new(0),
        entered: entered_tx,
        gate: gate.clone(),
    });
    let events = EventBus::default();
    let values = Arc::new(Mutex::new(Vec::new()));
    let captured = values.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |event| captured.lock().expect("events").push(event.clone())),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );

    let start = tokio::spawn(emitter.emit_session_start());
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("start entered timeout")
        .expect("start entered resolution");

    // Queue a Changed refresh behind the blocked Start, then drop it before it runs.
    let dropped_change = emitter.emit_if_changed();
    drop(dropped_change);

    // Mutate state and queue a later Changed: it must NOT stay coalesced into the dropped future.
    manager.records.lock().expect("records").push(second);
    let later_change = tokio::spawn(emitter.emit_if_changed());

    gate.add_permits(8);
    tokio::time::timeout(std::time::Duration::from_secs(5), start)
        .await
        .expect("start timeout")
        .expect("start join");
    tokio::time::timeout(std::time::Duration::from_secs(5), later_change)
        .await
        .expect("later change timeout")
        .expect("later change join");

    let last = values
        .lock()
        .expect("events")
        .last()
        .cloned()
        .expect("at least one event");
    assert_eq!(last["activeCount"], 2);
    assert_eq!(manager.lists.load(Ordering::SeqCst), 2);
    drop(subscription);
}

#[tokio::test]
async fn changed_after_shutdown_and_restart_is_not_coalesced_into_pre_shutdown_changed() {
    struct Gated {
        records: Mutex<Vec<TaskRecord>>,
        lists: AtomicUsize,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        gate: Arc<tokio::sync::Semaphore>,
    }
    impl ResumptionChannelManager for Gated {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            self.records.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            true
        }
        fn resolve_owned_team_member<'a>(
            &'a self,
            _: &'a TaskRecord,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            let entered = self.entered.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                let _ = entered.send(());
                let permit = gate.acquire().await.expect("gate open");
                permit.forget();
                true
            })
        }
    }
    let record = create_task_record(TaskRecordInput::default(), Some(1)).expect("record");
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let manager = Arc::new(Gated {
        records: Mutex::new(vec![record]),
        lists: AtomicUsize::new(0),
        entered: entered_tx,
        gate: gate.clone(),
    });
    let events = EventBus::default();
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );

    let start1 = tokio::spawn(emitter.emit_session_start());
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("start1 entered timeout")
        .expect("start1 entered resolution");

    // Queue Changed #1 -> Shutdown -> Start #2 -> Changed #2 while Start #1 is still blocked.
    // Shutdown/Start reset the coalescing slot so Changed #2 runs its own snapshot instead of
    // piggybacking onto Changed #1.
    let changed1 = tokio::spawn(emitter.emit_if_changed());
    let shutdown = tokio::spawn(emitter.emit_shutdown());
    let start2 = tokio::spawn(emitter.emit_session_start());
    let changed2 = tokio::spawn(emitter.emit_if_changed());

    gate.add_permits(16);
    for handle in [start1, changed1, shutdown, start2, changed2] {
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("emission timeout")
            .expect("emission join");
    }
    // start1 (#1), changed1 (#2), start2 (#3), changed2 (#4) each listed once.
    assert_eq!(manager.lists.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn coalesced_waiter_runs_refresh_when_leading_changed_is_dropped_before_running() {
    struct Gated {
        records: Mutex<Vec<TaskRecord>>,
        lists: AtomicUsize,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        gate: Arc<tokio::sync::Semaphore>,
    }
    impl ResumptionChannelManager for Gated {
        fn list(&self, _: &str) -> Vec<TaskRecord> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            self.records.lock().expect("records").clone()
        }
        fn was_background(&self, _: &str) -> bool {
            false
        }
        fn is_owned_team_member(&self, _: &TaskRecord, _: &str) -> bool {
            true
        }
        fn resolve_owned_team_member<'a>(
            &'a self,
            _: &'a TaskRecord,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            let entered = self.entered.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                let _ = entered.send(());
                let permit = gate.acquire().await.expect("gate open");
                permit.forget();
                true
            })
        }
    }
    let first = create_task_record(TaskRecordInput::default(), Some(1)).expect("first");
    let second = create_task_record(TaskRecordInput::default(), Some(2)).expect("second");
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let manager = Arc::new(Gated {
        records: Mutex::new(vec![first]),
        lists: AtomicUsize::new(0),
        entered: entered_tx,
        gate: gate.clone(),
    });
    let events = EventBus::default();
    let emitted: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = emitted.clone();
    let subscription = events.on(
        RESUMPTION_CHANNEL_STATE_EVENT,
        Arc::new(move |payload| {
            sink.lock().expect("emitted").push(payload.clone());
        }),
    );
    let emitter = QueuedResumptionChannelEmitter::new(
        events,
        manager.clone(),
        Arc::new(|| Some("session".into())),
    );

    let start = tokio::spawn(emitter.emit_session_start());
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx.recv())
        .await
        .expect("start entered timeout")
        .expect("start entered resolution");

    // Leading Changed is queued behind Start; second call coalesces onto its waiter list.
    let leading = emitter.emit_if_changed();
    let coalesced = emitter.emit_if_changed();
    manager.records.lock().expect("records").push(second);
    // Dropping the unstarted leading future must notify coalesced waiters with `false` so a live
    // waiter re-enqueues and publishes the mutation instead of losing it silently.
    drop(leading);

    let waiter = tokio::spawn(coalesced);
    gate.add_permits(16);
    for handle in [start, waiter] {
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("emission timeout")
            .expect("emission join");
    }
    assert_eq!(manager.lists.load(Ordering::SeqCst), 2);
    let last = emitted
        .lock()
        .expect("emitted")
        .last()
        .cloned()
        .expect("at least one event");
    assert_eq!(last["activeCount"], 2);
    drop(subscription);
}
