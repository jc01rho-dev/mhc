use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::manager::child_handle::{ManagedChildListener, Unsubscribe};
use crate::runners::RunnerOutcome;
use crate::shared::ManagedChildEvent;

struct RecordingPort {
    sent: Mutex<Vec<Value>>,
    listener: Mutex<Option<ManagedChildListener>>,
}

impl HostSessionPort for RecordingPort {
    fn send(&self, command: Value) -> Result<(), HostError> {
        self.sent.lock().expect("sent").push(command);
        Ok(())
    }
    fn get_state(&self) -> Result<Value, HostError> {
        Ok(json!({}))
    }
    fn on_event(&self, listener: ManagedChildListener) -> Unsubscribe {
        *self.listener.lock().expect("listener") = Some(listener);
        Box::new(|| {})
    }
    fn close(&self) -> Result<(), HostError> {
        Ok(())
    }
    fn detach(&self) -> Result<(), HostError> {
        Ok(())
    }
}

fn handle_with(
    attached: bool,
) -> (
    Arc<HostSessionHandle>,
    Arc<RecordingPort>,
    Arc<AtomicUsize>,
    Unsubscribe,
) {
    let port = Arc::new(RecordingPort {
        sent: Mutex::new(Vec::new()),
        listener: Mutex::new(None),
    });
    let opened = OpenedHostSession {
        session: HostSessionIdentity {
            routing_id: "route".into(),
            session_path: "path".into(),
            instance_id: "host".into(),
        },
        attached,
        durable_session_id: None,
        reported_model: None,
    };
    let handle = create_host_session_handle(
        "st_00000001".into(),
        Arc::clone(&port) as Arc<dyn HostSessionPort>,
        opened,
        Arc::new(|| RunnerOutcome::Cancelled),
    );
    let resumed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&resumed);
    let unsubscribe = handle.listeners.on_self_resumed(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    (handle, port, resumed, unsubscribe)
}

fn running_publications(port: &RecordingPort) -> usize {
    port.sent
        .lock()
        .expect("sent")
        .iter()
        .filter(|command| {
            command["type"] == "set_session_context" && command["patch"]["task_status"] == "running"
        })
        .count()
}

fn fire_agent_start(port: &RecordingPort) {
    let listener = port
        .listener
        .lock()
        .expect("listener")
        .clone()
        .expect("port listener");
    listener(&ManagedChildEvent::of("agent_start"));
}

#[test]
fn a_settled_turn_keeps_its_status_until_the_new_run_starts() {
    let (handle, port, resumed, _unsubscribe) = handle_with(true);
    assert!(handle.settled.load(Ordering::Acquire));
    assert!(handle.turn_settled.load(Ordering::Acquire));
    let before = running_publications(&port);

    handle.steer("keep going").expect("steer");

    assert_eq!(running_publications(&port), before);
    assert!(handle.settled.load(Ordering::Acquire));
    assert_eq!(resumed.load(Ordering::SeqCst), 0);

    fire_agent_start(&port);

    assert!(!handle.settled.load(Ordering::Acquire));
    assert!(!handle.turn_settled.load(Ordering::Acquire));
    assert_eq!(resumed.load(Ordering::SeqCst), 1);
}

#[test]
fn an_unsettled_turn_publishes_running_again_when_steered() {
    let (handle, port, _resumed, _unsubscribe) = handle_with(true);
    handle
        .teardown
        .publish_task_status(TaskStatus::Completed)
        .expect("completed status");
    handle.turn_settled.store(false, Ordering::Release);
    handle.settled.store(false, Ordering::Release);
    let before = running_publications(&port);

    handle.steer("keep going").expect("steer");

    assert_eq!(running_publications(&port), before + 1);
    assert!(!handle.settled.load(Ordering::Acquire));
}

#[test]
fn an_attached_idle_handle_keeps_its_settled_state_until_agent_start() {
    let (handle, port, resumed, _unsubscribe) = handle_with(true);
    assert!(handle.turn_settled.load(Ordering::Acquire));

    handle.steer("wake up").expect("steer");

    assert!(handle.settled.load(Ordering::Acquire));
    assert!(handle.turn_settled.load(Ordering::Acquire));
    assert_eq!(resumed.load(Ordering::SeqCst), 0);

    fire_agent_start(&port);

    assert_eq!(resumed.load(Ordering::SeqCst), 1);
}
