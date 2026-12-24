use crate::session_threads::spawn_timeout;
use crate::signals::StopDoubt;
use portable_pty::ChildKiller;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[derive(Debug)]
struct Recorder(mpsc::Sender<()>);

impl ChildKiller for Recorder {
    fn kill(&mut self) -> std::io::Result<()> {
        self.0.send(()).map_err(std::io::Error::other)
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Self(self.0.clone()))
    }
}

#[test]
fn released_deadline_terminates_without_signalling() {
    let (tx, rx) = mpsc::channel();
    let guard = spawn_timeout(
        Duration::from_secs(60),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(StopDoubt::default()),
        None,
        None,
        Box::new(Recorder(tx)),
        None,
    );
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        drop(guard);
        done_tx.send(()).unwrap();
    });

    done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
}

#[test]
fn detached_deadline_still_signals_running_child() {
    let (tx, rx) = mpsc::channel();
    let guard = spawn_timeout(
        Duration::from_millis(50),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(StopDoubt::default()),
        None,
        None,
        Box::new(Recorder(tx)),
        None,
    );
    guard.detach();

    rx.recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn timeout_hook_receives_pid_and_wraps_group_kill() {
    let (tx, rx) = mpsc::channel();
    let (hook_tx, hook_rx) = mpsc::channel();
    let guard = spawn_timeout(
        Duration::from_millis(20),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(StopDoubt::default()),
        Some(4242),
        None,
        Box::new(Recorder(tx)),
        Some(Box::new(move |pid, kill_group| {
            let _ = hook_tx.send((pid, "before"));
            kill_group();
            let _ = hook_tx.send((pid, "after"));
        })),
    );
    guard.detach();

    assert_eq!(
        hook_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        (Some(4242), "before")
    );
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        hook_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        (Some(4242), "after")
    );
}
