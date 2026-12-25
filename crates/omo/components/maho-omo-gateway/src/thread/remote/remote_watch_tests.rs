// allow: SIZE_OK — complete port of upstream device-service-watch.test.ts (#12719, #14748 review round 7)
//! Tests for `remote_watch.rs` (ported from `thread/remote/device-service-watch.test.ts`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::thread::remote::lookup_gate::{LookupGate, LookupStart};
use crate::thread::remote::ports::{RemoteLookupOutcome, WatchRecordHandler, WatchStatusHandler};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct LiveAttach {
    history: Mutex<Vec<WatchAttachEvent>>,
    listeners: Mutex<Vec<(u64, WatchEventListener)>>,
    next_listener_id: Mutex<u64>,
    ended: Mutex<bool>,
    detaches: Mutex<usize>,
    detach_notify: Arc<Notify>,
}

impl LiveAttach {
    fn new(snapshot_after_attach: bool) -> Arc<Self> {
        let history = if snapshot_after_attach {
            Vec::new()
        } else {
            vec![WatchAttachEvent::Snapshot {
                attach_id: 1,
                durable_session_id: Some("dur-1".to_owned()),
            }]
        };
        Arc::new(Self {
            history: Mutex::new(history),
            listeners: Mutex::new(Vec::new()),
            next_listener_id: Mutex::new(1),
            ended: Mutex::new(false),
            detaches: Mutex::new(0),
            detach_notify: Arc::new(Notify::new()),
        })
    }

    fn emit(&self, event: WatchAttachEvent) {
        {
            let mut h = lock(&self.history);
            if matches!(event, WatchAttachEvent::Snapshot { .. }) {
                h.clear();
            }
            h.push(event.clone());
        }
        let listeners: Vec<WatchEventListener> = lock(&self.listeners)
            .iter()
            .map(|(_, l)| Arc::clone(l))
            .collect();
        for listener in listeners {
            listener(event.clone());
        }
    }

    fn end(&self, reason: &str) {
        let event = WatchAttachEvent::Ended {
            reason: reason.to_owned(),
        };
        let listeners: Vec<WatchEventListener> = {
            let mut ended = lock(&self.ended);
            if *ended {
                return;
            }
            *ended = true;
            lock(&self.history).push(event.clone());
            lock(&self.listeners).drain(..).map(|(_, l)| l).collect()
        };
        for listener in listeners {
            listener(event.clone());
        }
    }
}

type HoldHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
type StateReadHook = Arc<dyn Fn(&FakeDevice) -> Result<(), String> + Send + Sync>;

struct FakeDevice {
    state: Mutex<Value>,
    failures: Mutex<usize>,
    snapshot_after_attach: bool,
    attaches: Mutex<Vec<String>>,
    live: Mutex<Vec<Arc<LiveAttach>>>,
    shared_attach: Mutex<Option<Arc<LiveAttach>>>,
    once_attach: Mutex<Option<Arc<LiveAttach>>>,
    locate_key: Mutex<Option<String>>,
    missing: Mutex<HashSet<String>>,
    connects: Mutex<usize>,
    delays: Mutex<Vec<u64>>,
    get_states: Mutex<usize>,
    on_hold: Mutex<Option<HoldHook>>,
    on_state_read: Mutex<Option<StateReadHook>>,
    lookup_gate: LookupGate,
}

impl FakeDevice {
    fn new(initial_state: Value, snapshot_after_attach: bool, fence_wait_ms: u64) -> Arc<Self> {
        let gate = LookupGate::new(
            |_device, _durable| LookupStart {
                answer: Box::pin(async {
                    RemoteLookupOutcome::Silent {
                        reason: "lookup_timeout".to_owned(),
                    }
                }),
                settled: Box::pin(std::future::pending()),
            },
            Duration::from_millis(fence_wait_ms),
        );
        Self::with_gate(initial_state, snapshot_after_attach, gate)
    }

    fn with_gate(
        initial_state: Value,
        snapshot_after_attach: bool,
        lookup_gate: LookupGate,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(initial_state),
            failures: Mutex::new(0),
            snapshot_after_attach,
            attaches: Mutex::new(Vec::new()),
            live: Mutex::new(Vec::new()),
            shared_attach: Mutex::new(None),
            once_attach: Mutex::new(None),
            locate_key: Mutex::new(None),
            missing: Mutex::new(HashSet::new()),
            connects: Mutex::new(1),
            delays: Mutex::new(Vec::new()),
            get_states: Mutex::new(0),
            on_hold: Mutex::new(None),
            on_state_read: Mutex::new(None),
            lookup_gate,
        })
    }

    fn current(&self) -> Arc<LiveAttach> {
        lock(&self.live).last().expect("live attach").clone()
    }

    fn share_attach(&self, entry: Arc<LiveAttach>) {
        *lock(&self.shared_attach) = Some(entry);
    }

    fn hold_attach_once(&self, entry: Arc<LiveAttach>) {
        *lock(&self.once_attach) = Some(entry);
    }

    fn snapshot(&self, attach_id: u64) {
        self.current().emit(WatchAttachEvent::Snapshot {
            attach_id,
            durable_session_id: None,
        });
    }

    fn records(&self, attach_id: u64, records: Vec<Value>, seqs: Option<Vec<u64>>) {
        self.current().emit(WatchAttachEvent::Records {
            attach_id,
            records,
            seqs,
        });
    }

    fn drop_connection(&self) {
        *lock(&self.connects) += 1;
        let current = self.current();
        current.end("closed");
    }

    fn link(self: &Arc<Self>) -> WatchLink {
        let dev_hold = Arc::clone(self);
        let dev_state = Arc::clone(self);
        let dev_locate = Arc::clone(self);
        let dev_delay = Arc::clone(self);
        WatchLink {
            hold: Arc::new(move |_device, session_id| {
                let me = Arc::clone(&dev_hold);
                Box::pin(async move {
                    lock(&me.attaches).push(session_id.clone());
                    let hook = lock(&me.on_hold).clone();
                    if let Some(hook) = hook {
                        hook(&session_id)?;
                    }
                    if lock(&me.missing).contains(&session_id) {
                        return Err("session_not_found".to_owned());
                    }
                    let entry = match lock(&me.once_attach).take() {
                        Some(entry) => {
                            lock(&me.live).push(Arc::clone(&entry));
                            entry
                        }
                        None => {
                            let mut shared = lock(&me.shared_attach);
                            match shared.clone() {
                                Some(existing) if !*lock(&existing.ended) => existing,
                                _ => {
                                    let fresh = LiveAttach::new(me.snapshot_after_attach);
                                    lock(&me.live).push(Arc::clone(&fresh));
                                    if shared.is_some() {
                                        *shared = Some(Arc::clone(&fresh));
                                    }
                                    fresh
                                }
                            }
                        }
                    };
                    let history = lock(&entry.history).clone();
                    let entry_sub = Arc::clone(&entry);
                    let entry_rel = Arc::clone(&entry);
                    Ok(WatchHeldAttach {
                        history,
                        subscribe: Box::new(move |listener| {
                            let id = {
                                let mut next = lock(&entry_sub.next_listener_id);
                                let id = *next;
                                *next += 1;
                                id
                            };
                            if !*lock(&entry_sub.ended) {
                                lock(&entry_sub.listeners).push((id, listener));
                            }
                            let entry_unsub = Arc::clone(&entry_sub);
                            Box::new(move || {
                                lock(&entry_unsub.listeners).retain(|(lid, _)| *lid != id);
                            })
                        }),
                        release: Arc::new(move || {
                            *lock(&entry_rel.detaches) += 1;
                            entry_rel.detach_notify.notify_waiters();
                        }),
                    })
                })
            }),
            get_state: Arc::new(move |_device, _session_id| {
                let me = Arc::clone(&dev_state);
                Box::pin(async move {
                    *lock(&me.get_states) += 1;
                    let hook = lock(&me.on_state_read).clone();
                    if let Some(hook) = hook
                        && let Err(reason) = hook(&me)
                    {
                        return RemoteCommandOutcome::Refused {
                            reason,
                            detail: None,
                        };
                    }
                    let mut failures = lock(&me.failures);
                    if *failures > 0 {
                        *failures -= 1;
                        return RemoteCommandOutcome::Refused {
                            reason: "engine_failed".to_owned(),
                            detail: None,
                        };
                    }
                    drop(failures);
                    let state = lock(&me.state).clone();
                    RemoteCommandOutcome::Ok {
                        response: json!({ "data": state }),
                        local: false,
                        located: None,
                    }
                })
            }),
            locate: Arc::new(move |_device, _durable| {
                let me = Arc::clone(&dev_locate);
                Box::pin(async move {
                    let key_res = me
                        .lookup_gate
                        .admit(|| {
                            let key = lock(&me.locate_key).clone();
                            async move { key }
                        })
                        .await
                        .map_err(WatchLocateError::FenceRefused)?;
                    key_res.ok_or_else(|| WatchLocateError::Failed("session_not_found".to_owned()))
                })
            }),
            delay: Arc::new(move |ms| {
                let me = Arc::clone(&dev_delay);
                Box::pin(async move {
                    lock(&me.delays).push(ms);
                })
            }),
        }
    }
}

struct Recorder {
    log: Arc<Mutex<Vec<String>>>,
    notify: Arc<Notify>,
}

impl Recorder {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    fn handlers(&self) -> RemoteWatchHandlers {
        let log_rec = Arc::clone(&self.log);
        let notify_rec = Arc::clone(&self.notify);
        let log_res = Arc::clone(&self.log);
        let notify_res = Arc::clone(&self.notify);
        let log_lost = Arc::clone(&self.log);
        let notify_lost = Arc::clone(&self.notify);
        RemoteWatchHandlers {
            record: Arc::new(move |record| {
                let kind = record
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("undefined");
                let turn = record
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(|t| format!(" {t}"))
                    .unwrap_or_default();
                lock(&log_rec).push(format!("record {kind}{turn}"));
                notify_rec.notify_waiters();
                Ok(())
            }),
            status: None,
            resynced: Some(Arc::new(move |resync| {
                let from = resync.from.as_deref().unwrap_or("-");
                let settled = resync.settled_turns.join(",");
                let restarted = if resync.restarted { " restarted" } else { "" };
                lock(&log_res).push(format!(
                    "resync {from} -> {} settled=[{settled}]{restarted}",
                    resync.state.status
                ));
                notify_res.notify_waiters();
                Ok(())
            })),
            lost: Some(Arc::new(move |reason| {
                lock(&log_lost).push(format!("lost {reason}"));
                notify_lost.notify_waiters();
                Ok(())
            })),
        }
    }

    async fn until(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let fut = self.notify.notified();
            if lock(&self.log).len() >= count {
                return;
            }
            tokio::time::timeout_at(deadline, fut)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {count} events, saw {:?}",
                        *lock(&self.log)
                    )
                });
        }
    }

    fn entries(&self) -> Vec<String> {
        lock(&self.log).clone()
    }
}

fn running_state() -> Value {
    json!({ "isStreaming": true, "currentTurnId": "7", "durableSessionId": "dur-1" })
}

fn idle_state() -> Value {
    json!({ "isStreaming": false, "durableSessionId": "dur-1" })
}

async fn watching(
    device: &Arc<FakeDevice>,
    handlers: RemoteWatchHandlers,
    baseline: bool,
) -> RemoteSessionWatch {
    match open_session_watch(
        device.link(),
        "b",
        "s1",
        handlers,
        RemoteWatchOptions { baseline },
    )
    .await
    {
        RemoteWatchOutcome::Ok { watch } => watch,
        RemoteWatchOutcome::Refused { reason } => panic!("watch refused: {reason}"),
    }
}

#[tokio::test]
async fn only_records_written_after_attach_reach_handler_none_after_stop_and_ended_settles_stopped()
{
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), false).await;
    device.records(1, vec![json!({ "type": "new" })], None);
    seen.until(1).await;
    watch.stop();
    device.records(1, vec![json!({ "type": "after-stop" })], None);
    assert_eq!(seen.entries(), vec!["record new"]);
    assert_eq!(watch.ended.await, "stopped");
}

#[tokio::test]
async fn resync_reports_settled_turn_once_and_late_agent_settled_is_not_reported_again() {
    let device = FakeDevice::new(running_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    assert_eq!(
        watch.initial,
        Some(RemoteSessionState {
            status: "running".into(),
            session_id: "s1".into(),
            durable_session_id: Some("dur-1".into()),
            current_turn_id: Some("7".into()),
        })
    );
    *lock(&device.state) = idle_state();
    device.snapshot(2);
    seen.until(1).await;
    device.records(
        2,
        vec![
            json!({ "type": "agent_settled", "turnId": "7" }),
            json!({ "type": "agent_start", "turnId": "8" }),
            json!({ "type": "agent_settled", "turnId": "8" }),
        ],
        None,
    );
    seen.until(3).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec![
            "resync running -> idle settled=[7]",
            "record agent_start 8",
            "record agent_settled 8",
        ]
    );
}

#[tokio::test]
async fn first_snapshot_arriving_after_watch_starts_only_positions_the_watch() {
    let device = FakeDevice::new(idle_state(), true, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    device.snapshot(1);
    device.records(1, vec![json!({ "type": "agent_start" })], None);
    seen.until(1).await;
    watch.stop();
    assert_eq!(seen.entries(), vec!["record agent_start"]);
}

#[tokio::test]
async fn repeated_stream_seqs_within_attach_are_dropped_and_every_other_record_arrives_once() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    device.records(
        1,
        vec![json!({ "type": "a" }), json!({ "type": "b" })],
        Some(vec![3, 9]),
    );
    device.records(
        1,
        vec![json!({ "type": "b" }), json!({ "type": "c" })],
        Some(vec![9, 12]),
    );
    device.records(1, vec![json!({ "type": "d" })], None);
    seen.until(4).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec!["record a", "record b", "record c", "record d"]
    );
}

#[tokio::test]
async fn connection_close_reports_lost_once_reconnects_reattaches_and_resyncs() {
    let device = FakeDevice::new(running_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    *lock(&device.state) = idle_state();
    device.drop_connection();
    seen.until(2).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec!["lost closed", "resync running -> idle settled=[7]"]
    );
    assert_eq!(*lock(&device.connects), 2);
    assert_eq!(*lock(&device.attaches), vec!["s1", "s1"]);
}

#[tokio::test]
async fn session_replaced_relocates_by_durable_id_reattaches_and_resyncs_as_restarted() {
    let device = FakeDevice::new(running_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    *lock(&device.state) = idle_state();
    *lock(&device.locate_key) = Some("s1-after".to_owned());
    device.current().end("session_replaced");
    seen.until(1).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec!["resync running -> idle settled=[7] restarted"]
    );
    assert_eq!(*lock(&device.attaches), vec!["s1", "s1-after"]);
}

#[tokio::test]
async fn get_state_failures_back_off_doubling_report_lost_once_and_resync_when_answered() {
    let device = FakeDevice::new(running_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    *lock(&device.state) = idle_state();
    *lock(&device.failures) = 3;
    device.snapshot(2);
    seen.until(2).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec!["lost engine_failed", "resync running -> idle settled=[7]"]
    );
    assert_eq!(*lock(&device.delays), vec![1_000, 2_000, 4_000]);
}

#[tokio::test]
async fn solo_lookup_holding_fence_causes_watch_relocate_to_back_off_and_retry_until_solo_settles()
{
    let (solo_tx, solo_rx) = oneshot::channel::<()>();
    let solo_rx = Arc::new(Mutex::new(Some(solo_rx)));
    let gate = LookupGate::new(
        move |_device, _durable| {
            let rx = lock(&solo_rx).take();
            LookupStart {
                answer: Box::pin(async {
                    RemoteLookupOutcome::Silent {
                        reason: "lookup_timeout".to_owned(),
                    }
                }),
                settled: Box::pin(async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                }),
            }
        },
        Duration::from_millis(20),
    );
    let device = FakeDevice::with_gate(running_state(), false, gate.clone());
    let solo_tx = Arc::new(Mutex::new(Some(solo_tx)));
    let delays_dev = Arc::clone(&device);
    let solo_tx_delay = Arc::clone(&solo_tx);
    let mut link = device.link();
    link.delay = Arc::new(move |ms| {
        let dev = Arc::clone(&delays_dev);
        let tx = lock(&solo_tx_delay).take();
        Box::pin(async move {
            lock(&dev.delays).push(ms);
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
        })
    });

    let seen = Recorder::new();
    let watch = match open_session_watch(
        link,
        "b",
        "s1",
        seen.handlers(),
        RemoteWatchOptions { baseline: true },
    )
    .await
    {
        RemoteWatchOutcome::Ok { watch } => watch,
        RemoteWatchOutcome::Refused { reason } => panic!("watch refused: {reason}"),
    };

    assert_eq!(
        gate.lookup_alone("c", "0195f0c2-1a2b-7c3d-8e4f-00000000c0a1", 5_000)
            .await,
        Some(RemoteLookupOutcome::Silent {
            reason: "lookup_timeout".into()
        })
    );
    *lock(&device.state) = idle_state();
    *lock(&device.locate_key) = Some("s1-after".to_owned());
    device.current().end("session_replaced");
    seen.until(2).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec![
            "lost lookup_fence_timeout",
            "resync running -> idle settled=[7] restarted",
        ]
    );
    assert_eq!(*lock(&device.attaches), vec!["s1", "s1-after"]);
    assert_eq!(*lock(&device.delays), vec![1_000]);
    assert_eq!(watch.ended.await, "stopped");
}

#[tokio::test]
async fn relocated_watch_whose_new_key_is_not_listed_ends_with_attach_reason() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let watch = watching(&device, Recorder::new().handlers(), true).await;
    *lock(&device.locate_key) = Some("s1-after".to_owned());
    lock(&device.missing).insert("s1-after".to_owned());
    device.current().end("session_replaced");
    assert_eq!(watch.ended.await, "session_replaced");
    assert_eq!(*lock(&device.attaches), vec!["s1", "s1-after"]);
}

#[tokio::test]
async fn session_closed_and_peer_revoked_end_watch_without_reattach() {
    for (reason, expected) in [
        ("session_closed", "session_closed"),
        ("peer_revoked", "access:peer_revoked"),
    ] {
        let device = FakeDevice::new(idle_state(), false, 5_000);
        let watch = watching(&device, Recorder::new().handlers(), true).await;
        device.current().end(reason);
        assert_eq!(watch.ended.await, expected);
        assert_eq!(*lock(&device.attaches), vec!["s1"]);
    }
}

#[tokio::test]
async fn handler_failure_ends_only_that_watch_with_listener_failed() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let mut bad_handlers = Recorder::new().handlers();
    bad_handlers.record = Arc::new(|_| Err("boom".to_owned()));
    let throwing = watching(&device, bad_handlers, true).await;
    device.records(1, vec![json!({ "type": "one" })], None);
    assert_eq!(throwing.ended.await, "listener_failed");
}

#[tokio::test]
async fn backlog_past_queue_bound_compacts_content_and_forces_one_resync() {
    let device = FakeDevice::new(running_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    *lock(&device.state) = idle_state();
    let mut burst: Vec<Value> = (0..300)
        .map(|_| json!({ "type": "message_update" }))
        .collect();
    burst.push(json!({ "type": "agent_settled", "turnId": "7" }));
    device.records(1, burst, None);
    seen.until(1).await;
    watch.stop();
    assert_eq!(seen.entries(), vec!["resync running -> idle settled=[7]"]);
}

type StopSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

async fn batch_ends_when_handler_stops_watch(stop_at: &str) {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stop_slot: StopSlot = Arc::new(Mutex::new(None));
    let seen_record = Arc::clone(&seen);
    let stop_record = Arc::clone(&stop_slot);
    let record_stops = stop_at == "record";
    let record: WatchRecordHandler = Arc::new(move |value| {
        lock(&seen_record).push(
            value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        );
        if record_stops {
            let stop = lock(&stop_record).clone();
            if let Some(stop) = stop {
                stop();
            }
        }
        Ok(())
    });
    let seen_status = Arc::clone(&seen);
    let stop_status = Arc::clone(&stop_slot);
    let status_stops = stop_at == "status";
    let status: WatchStatusHandler = Arc::new(move |change| {
        lock(&seen_status).push(change.to.clone());
        if status_stops {
            let stop = lock(&stop_status).clone();
            if let Some(stop) = stop {
                stop();
            }
        }
        Ok(())
    });
    let handlers = RemoteWatchHandlers {
        record,
        status: Some(status),
        resynced: None,
        lost: None,
    };
    let watch = watching(&device, handlers, false).await;
    *lock(&stop_slot) = Some(Arc::clone(&watch.stop));
    device.records(
        1,
        vec![
            json!({ "type": "agent_start" }),
            json!({ "type": "message_update" }),
        ],
        None,
    );
    assert_eq!(watch.ended.await, "stopped");
    let expected: Vec<String> = if record_stops {
        vec!["agent_start".to_owned()]
    } else {
        vec!["agent_start".to_owned(), "running".to_owned()]
    };
    assert_eq!(*lock(&seen), expected);
}

#[tokio::test]
async fn record_handler_stopping_watch_ends_batch_at_that_callback() {
    batch_ends_when_handler_stops_watch("record").await;
}

#[tokio::test]
async fn status_handler_stopping_watch_ends_batch_at_that_callback() {
    batch_ends_when_handler_stops_watch("status").await;
}

#[tokio::test]
async fn one_of_two_watches_stopping_before_a_replacement_attach_leaves_only_live_recovering() {
    for fails in [false, true] {
        let device = FakeDevice::new(idle_state(), false, 5_000);
        let stop_slot: StopSlot = Arc::new(Mutex::new(None));
        let first_replacement = Arc::new(Mutex::new(true));
        let hook: HoldHook = {
            let stop_slot = Arc::clone(&stop_slot);
            let first_replacement = Arc::clone(&first_replacement);
            Arc::new(move |key: &str| -> Result<(), String> {
                if key != "replacement" {
                    return Ok(());
                }
                {
                    let mut pending = lock(&first_replacement);
                    if !*pending {
                        return Ok(());
                    }
                    *pending = false;
                }
                let stop = lock(&stop_slot).clone();
                if let Some(stop) = stop {
                    stop();
                }
                if fails {
                    return Err(String::new());
                }
                Ok(())
            })
        };
        *lock(&device.on_hold) = Some(hook);
        let stopped = Recorder::new();
        let live = Recorder::new();
        let first = watching(&device, stopped.handlers(), false).await;
        *lock(&stop_slot) = Some(Arc::clone(&first.stop));
        let second = watching(&device, live.handlers(), false).await;
        *lock(&device.locate_key) = Some("replacement".to_owned());

        let attaches: Vec<Arc<LiveAttach>> = lock(&device.live).clone();
        for attach in attaches {
            attach.end("session_replaced");
        }
        let resync_line = "resync - -> idle settled=[] restarted";
        let mut waited = 1;
        loop {
            live.until(waited).await;
            if live.entries().last().map(String::as_str) == Some(resync_line) {
                break;
            }
            waited += 1;
        }
        second.stop();
        assert_eq!(first.ended.await, "stopped");
        assert!(stopped.entries().is_empty());
        assert_eq!(live.entries().last().map(String::as_str), Some(resync_line));
        assert_eq!(*lock(&device.get_states), 1);
    }
}

#[tokio::test]
async fn two_overflows_drain_one_resync_before_next_live_record() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    let backlog: Vec<Value> = (0..300)
        .map(|_| json!({ "type": "message_update" }))
        .collect();
    device.records(1, backlog.clone(), None);
    device.records(1, backlog, None);
    device.records(
        1,
        vec![json!({ "type": "agent_start", "turnId": "8" })],
        None,
    );
    seen.until(2).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec!["resync idle -> idle settled=[]", "record agent_start 8"]
    );
}

#[tokio::test]
async fn relocated_first_read_failing_during_a_detach_keeps_the_restart() {
    for gone in [false, true] {
        let device = FakeDevice::new(idle_state(), false, 5_000);
        *lock(&device.failures) = 1;
        let reads = Arc::new(Mutex::new(0usize));
        let hook: StateReadHook = {
            let reads = Arc::clone(&reads);
            Arc::new(move |dev: &FakeDevice| -> Result<(), String> {
                let read = {
                    let mut n = lock(&reads);
                    *n += 1;
                    *n
                };
                if read == 1 {
                    dev.current().end("peer_detached");
                }
                if read == 2 && gone {
                    *lock(&dev.locate_key) = None;
                    return Err("session_not_found".to_owned());
                }
                Ok(())
            })
        };
        *lock(&device.on_state_read) = Some(hook);
        *lock(&device.locate_key) = Some("s1-after".to_owned());
        let seen = Recorder::new();
        let watch = watching(&device, seen.handlers(), false).await;

        device.current().end("session_replaced");
        if gone {
            assert_eq!(watch.ended.await, "session_replaced");
            assert_eq!(seen.entries(), vec!["lost peer_detached"]);
        } else {
            seen.until(2).await;
            device.snapshot(2);
            seen.until(3).await;
            watch.stop();
            assert_eq!(
                seen.entries(),
                vec![
                    "lost peer_detached",
                    "resync - -> idle settled=[] restarted",
                    "resync idle -> idle settled=[]",
                ]
            );
        }
        assert_eq!(*lock(&device.attaches), vec!["s1", "s1-after", "s1-after"]);
        assert_eq!(*lock(&device.delays), vec![1_000]);
    }
}

async fn recovery_state_read_racing_its_failure(reason: &str, retry: bool, loss: Option<&str>) {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    *lock(&device.failures) = 1;
    let reads = Arc::new(Mutex::new(0usize));
    let hook: StateReadHook = {
        let reads = Arc::clone(&reads);
        let reason = reason.to_owned();
        Arc::new(move |dev: &FakeDevice| -> Result<(), String> {
            let read = {
                let mut n = lock(&reads);
                *n += 1;
                *n
            };
            if read == 1 {
                dev.current().end(&reason);
            }
            if read == 2 {
                dev.records(
                    1,
                    vec![json!({ "type": "agent_start", "turnId": "8" })],
                    Some(vec![1]),
                );
                dev.records(1, vec![json!({ "type": "marker" })], None);
            }
            Ok(())
        })
    };
    *lock(&device.on_state_read) = Some(hook);
    *lock(&device.locate_key) = Some("s1-after".to_owned());
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), false).await;

    if retry {
        device.current().end("closed");
    } else {
        device.snapshot(2);
    }
    seen.until(if loss.is_none() { 3 } else { 4 }).await;
    watch.stop();

    let mut expected = Vec::new();
    if let Some(loss) = loss {
        expected.push(format!("lost {loss}"));
    }
    expected.push(format!(
        "resync - -> idle settled=[]{}",
        if loss.is_none() { " restarted" } else { "" }
    ));
    expected.push("record agent_start 8".to_owned());
    expected.push("record marker".to_owned());
    assert_eq!(seen.entries(), expected);
    let expected_attaches = if retry {
        vec!["s1", "s1", "s1"]
    } else if loss.is_none() {
        vec!["s1", "s1-after"]
    } else {
        vec!["s1", "s1"]
    };
    assert_eq!(*lock(&device.attaches), expected_attaches);
    assert_eq!(*lock(&reads), 2);
    let expected_delays: Vec<u64> = if loss.is_none() {
        Vec::new()
    } else {
        vec![1_000]
    };
    assert_eq!(*lock(&device.delays), expected_delays);
}

#[tokio::test]
async fn recovery_state_read_racing_failure_delivers_first_replacement_record() {
    for (reason, retry, loss) in [
        ("peer_detached", false, Some("peer_detached")),
        ("peer_detached", true, Some("closed")),
        ("session_replaced", false, None),
        ("session_closed", false, None),
    ] {
        recovery_state_read_racing_its_failure(reason, retry, loss).await;
    }
}

// omo#17199: a status kept by compaction stays behind the snapshot queued before it.
#[tokio::test]
async fn new_snapshot_and_overflow_keep_the_retained_status_after_the_resync_once() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), true).await;
    let status = json!({ "type": "session_status", "status": "idle" });
    let mut batch: Vec<Value> = (0..256)
        .map(|_| json!({ "type": "message_update" }))
        .collect();
    batch.push(status.clone());
    let seqs: Vec<u64> = (1..=batch.len() as u64).collect();
    device.snapshot(2);
    device.records(2, batch, Some(seqs));
    device.records(
        2,
        vec![status, json!({ "type": "agent_start", "turnId": "8" })],
        Some(vec![257, 258]),
    );
    seen.until(3).await;
    watch.stop();
    assert_eq!(
        seen.entries(),
        vec![
            "resync idle -> idle settled=[]",
            "record session_status",
            "record agent_start 8",
        ]
    );
}

// omo: stopped watches must release listeners and holds on a reused remote attachment.
#[tokio::test]
async fn stopped_watches_release_a_reused_attach_and_survivors_recover() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let shared = LiveAttach::new(false);
    device.share_attach(Arc::clone(&shared));

    let stopped = Recorder::new();
    let first = watching(&device, stopped.handlers(), false).await;
    assert_eq!(lock(&shared.listeners).len(), 1);
    first.stop();
    assert_eq!(first.ended.await, "stopped");
    assert!(lock(&shared.listeners).is_empty());
    assert_eq!(*lock(&shared.detaches), 1);

    let left = Recorder::new();
    let right = Recorder::new();
    let a = watching(&device, left.handlers(), false).await;
    let b = watching(&device, right.handlers(), false).await;
    assert_eq!(lock(&shared.listeners).len(), 2);
    for _ in 0..32 {
        let neighbour = watching(&device, stopped.handlers(), false).await;
        neighbour.stop();
        assert_eq!(neighbour.ended.await, "stopped");
    }
    assert_eq!(lock(&shared.listeners).len(), 2);
    assert_eq!(*lock(&shared.detaches), 33);
    assert!(stopped.entries().is_empty());

    shared.end("peer_detached");
    left.until(2).await;
    right.until(2).await;
    let recovered = device.current();
    assert_ne!(Arc::as_ptr(&recovered), Arc::as_ptr(&shared));
    a.stop();
    b.stop();
    assert_eq!(a.ended.await, "stopped");
    assert_eq!(b.ended.await, "stopped");
    assert!(lock(&recovered.listeners).is_empty());
    assert!(stopped.entries().is_empty());
    for seen in [&left, &right] {
        assert_eq!(
            seen.entries(),
            vec!["lost peer_detached", "resync - -> idle settled=[]"]
        );
    }
}

// A hold on a reused attachment can arrive after that attachment already ended.
#[tokio::test]
async fn a_hold_arriving_after_the_attach_ended_replays_the_end() {
    let device = FakeDevice::new(idle_state(), false, 5_000);
    let ended = LiveAttach::new(false);
    ended.end("peer_detached");
    device.hold_attach_once(Arc::clone(&ended));

    let seen = Recorder::new();
    let watch = watching(&device, seen.handlers(), false).await;
    seen.until(2).await;
    watch.stop();
    assert_eq!(watch.ended.await, "stopped");
    assert_eq!(
        seen.entries(),
        vec!["lost peer_detached", "resync - -> idle settled=[]"]
    );
    assert_eq!(*lock(&ended.detaches), 1);
    assert!(lock(&ended.listeners).is_empty());
    assert_eq!(*lock(&device.attaches), vec!["s1", "s1"]);
}
