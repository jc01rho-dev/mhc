//! Port of `packages/omo-senpi/src/components/memory/head-log-watch.ts`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::{fs, thread};

use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};

use crate::device_session::path_created_watch::{stop_on_drop, watch_path_created};

// A HEAD that keeps vanishing and reappearing while its watch is armed must not recurse without bound.
const MAX_REARMS_WITHOUT_EVENT: usize = 6;

enum Signal {
    Direct(u64, notify::Result<notify::Event>),
    Created(u64),
    Stop,
}

struct HeadLogWatch {
    git_dir: PathBuf,
    log: PathBuf,
    generation: u64,
    events: mpsc::Sender<Signal>,
    // Only one of the direct and creation watches is active at a time.
    close: Option<Box<dyn FnOnce() + Send>>,
    stopped: Arc<AtomicBool>,
    rearms_without_event: usize,
    on_change: Arc<dyn Fn() + Send + Sync>,
    warn: Arc<dyn Fn(&str) + Send + Sync>,
}

impl HeadLogWatch {
    fn reset(&mut self) {
        self.generation += 1;
        if let Some(close) = self.close.take() {
            close();
        }
    }

    fn try_rearm(&mut self) -> bool {
        self.rearms_without_event += 1;
        if self.rearms_without_event <= MAX_REARMS_WITHOUT_EVENT {
            return true;
        }
        self.reset();
        (self.warn)(&format!(
            "memory sync: cannot watch {} for local commits (the HEAD reflog kept changing while its watch was armed); local edits sync on the next stream event or restart",
            self.log.display()
        ));
        self.stopped.store(true, Ordering::Release);
        false
    }

    fn arm_waiting_for_creation(&mut self, observed_missing: bool) -> bool {
        if !self.git_dir.exists() && !self.git_dir.parent().is_some_and(Path::exists) {
            return false;
        }
        if !self.try_rearm() {
            return false;
        }
        self.reset();
        let generation = self.generation;
        let events = self.events.clone();
        self.close = Some(watch_path_created(&self.log, move || {
            let _ = events.send(Signal::Created(generation));
        }));
        // Close the gap between the caller observing absence and watch_path_created:
        // the latter intentionally ignores a target that exists at its entry.
        if observed_missing && self.log.exists() {
            let _ = self.events.send(Signal::Created(generation));
        }
        true
    }

    fn arm_direct(&mut self) {
        if !self.try_rearm() {
            return;
        }
        self.reset();
        let generation = self.generation;
        let events = self.events.clone();
        let started = notify::recommended_watcher(move |event| {
            let _ = events.send(Signal::Direct(generation, event));
        })
        .and_then(|mut watcher| {
            watcher.watch(&self.log, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        });
        match started {
            Ok(watcher) => self.close = Some(Box::new(move || drop(watcher))),
            Err(error) => {
                if !self.arm_waiting_for_creation(!self.log.exists()) {
                    (self.warn)(&format!(
                        "memory sync: cannot watch {} for local commits ({error}); local edits sync on the next stream event or restart",
                        self.log.display()
                    ));
                }
            }
        }
    }

    fn file_state(&self) -> Option<(u64, Option<std::time::SystemTime>)> {
        fs::metadata(&self.log)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    }

    fn notify_and_rearm(&mut self) {
        let before = self.file_state();
        (self.on_change)();
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if self.log.exists() {
            self.arm_direct();
        } else {
            self.arm_waiting_for_creation(true);
        }
        // A writer woken by on_change may append before the replacement watch is live.
        if self.file_state() != before && !self.stopped.load(Ordering::Acquire) {
            (self.on_change)();
        }
    }

    fn handle(&mut self, signal: Signal) {
        match signal {
            Signal::Created(generation) if generation == self.generation => self.notify_and_rearm(),
            Signal::Direct(generation, event) if generation == self.generation => match event {
                Ok(event) if matches!(event.kind, EventKind::Access(_)) => {}
                Ok(event) => {
                    self.rearms_without_event = 0;
                    // Some backends report atomic replacement as removal of the watched inode.
                    if matches!(
                        event.kind,
                        EventKind::Modify(ModifyKind::Name(_)) | EventKind::Remove(_)
                    ) {
                        self.notify_and_rearm();
                    } else {
                        (self.on_change)();
                    }
                }
                Err(error) => {
                    if !self.arm_waiting_for_creation(!self.log.exists()) {
                        (self.warn)(&format!(
                            "memory sync: the HEAD reflog watch stopped ({error})"
                        ));
                    }
                }
            },
            _ => {}
        }
    }
}

/// Watches `<git_dir>/logs/HEAD` for local commits, including its first creation and replacement.
pub fn watch_head_log(
    git_dir: &Path,
    on_change: Arc<dyn Fn() + Send + Sync>,
    warn: Arc<dyn Fn(&str) + Send + Sync>,
) -> Box<dyn FnOnce() + Send> {
    let (events, rx) = mpsc::channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let mut watch = HeadLogWatch {
        git_dir: git_dir.to_owned(),
        log: git_dir.join("logs").join("HEAD"),
        generation: 0,
        events: events.clone(),
        close: None,
        stopped: stopped.clone(),
        rearms_without_event: 0,
        on_change,
        warn,
    };
    if watch.log.exists() || !watch.arm_waiting_for_creation(true) {
        watch.arm_direct();
    }
    if watch.close.is_none() {
        return Box::new(|| {});
    }
    // Serialize transitions away from notify's backend thread, so closing or replacing a
    // watcher in response to one of its own events cannot wait on that same thread.
    let worker = thread::spawn(move || {
        while let Ok(signal) = rx.recv() {
            if watch.stopped.load(Ordering::Acquire) || matches!(signal, Signal::Stop) {
                break;
            }
            watch.handle(signal);
        }
        watch.reset();
    });
    stop_on_drop(move || {
        stopped.store(true, Ordering::Release);
        let _ = events.send(Signal::Stop);
        if thread::current().id() != worker.thread().id() {
            let _ = worker.join();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    fn watch_fixture(dir: &Path) -> (HeadLogWatch, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
        let git_dir = dir.join(".git");
        fs::create_dir_all(git_dir.join("logs")).expect("logs dir");
        let (events, _rx) = mpsc::channel();
        let warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let changes = Arc::new(AtomicUsize::new(0));
        let warn_sink = Arc::clone(&warnings);
        let change_sink = Arc::clone(&changes);
        let watch = HeadLogWatch {
            git_dir: git_dir.clone(),
            log: git_dir.join("logs").join("HEAD"),
            generation: 0,
            events,
            close: None,
            stopped: Arc::new(AtomicBool::new(false)),
            rearms_without_event: 0,
            on_change: Arc::new(move || {
                change_sink.fetch_add(1, Ordering::SeqCst);
            }),
            warn: Arc::new(move |message: &str| {
                warn_sink
                    .lock()
                    .expect("warn sink")
                    .push(message.to_string());
            }),
        };
        (watch, warnings, changes)
    }

    #[test]
    fn try_rearm_stops_and_warns_once_the_cap_is_reached() {
        let dir = tempfile::tempdir().unwrap();
        let (mut watch, warnings, _) = watch_fixture(dir.path());
        let closed = Arc::new(AtomicBool::new(false));
        let closed_in = Arc::clone(&closed);
        watch.close = Some(Box::new(move || {
            closed_in.store(true, Ordering::SeqCst);
        }));
        for _ in 0..MAX_REARMS_WITHOUT_EVENT {
            assert!(watch.try_rearm());
        }
        assert_eq!(watch.rearms_without_event, MAX_REARMS_WITHOUT_EVENT);
        let generation = watch.generation;

        assert!(!watch.try_rearm());

        assert!(watch.stopped.load(Ordering::Acquire));
        assert!(closed.load(Ordering::SeqCst));
        assert!(watch.close.is_none());
        assert_eq!(watch.generation, generation + 1);
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("HEAD reflog kept changing while its watch was armed"),
            "{}",
            warnings[0]
        );
    }

    #[test]
    fn a_real_watch_event_resets_the_rearm_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (mut watch, _, changes) = watch_fixture(dir.path());
        watch.rearms_without_event = MAX_REARMS_WITHOUT_EVENT;
        let event = notify::Event::new(notify::EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )));

        watch.handle(Signal::Direct(0, Ok(event)));

        assert_eq!(watch.rearms_without_event, 0);
        assert_eq!(changes.load(Ordering::SeqCst), 1);
        assert!(!watch.stopped.load(Ordering::Acquire));
    }

    #[test]
    fn an_access_event_neither_notifies_nor_resets_the_rearm_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (mut watch, _, changes) = watch_fixture(dir.path());
        watch.rearms_without_event = 3;
        let event = notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Open(
            notify::event::AccessMode::Any,
        )));

        watch.handle(Signal::Direct(0, Ok(event)));

        assert_eq!(watch.rearms_without_event, 3);
        assert_eq!(changes.load(Ordering::SeqCst), 0);
    }
}
